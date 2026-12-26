//! The cursor survives local ACK. Each group advances only after the complete
//! next envelope and its cursor have committed in the same transaction.
mod directory;
mod outbox;
pub(crate) use directory::DirectoryUpdate;

use crate::messages::Msg;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use semver::Version;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path, sync::Arc};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct Inbox(Arc<Mutex<Connection>>);

#[derive(Clone, Deserialize)]
pub struct Membership {
    pub group_id: String,
    pub group_name: String,
    pub epoch: String,
    pub live_after: i64,
    pub alias: Option<String>,
    pub notify: String,
    small_group: Option<SmallGroup>,
}

impl Membership {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.group_id.is_empty() && !self.epoch.is_empty() && self.live_after >= 0,
            "invalid membership"
        );
        ensure!(
            matches!(self.notify.as_str(), "all" | "mentions" | "mute"),
            "invalid preference"
        );
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
struct SmallGroup {
    cycle_id: String,
    dissolve_at: i64,
}

#[derive(Deserialize)]
pub struct Snapshot {
    pub muse_id: String,
    server_version: Option<String>,
    // A complete set for this recipient, independent of the event page.
    // Older servers omit it and cannot retire pending actions this way.
    pending_action_ids: Option<Vec<String>>,
    pub groups: Vec<Membership>,
    pub events: Vec<Value>,
}

#[derive(Clone, Copy, Default)]
pub struct Filter {
    pub personal_only: bool,
    pub wake_only: bool,
}

pub struct Batch {
    pub messages: Vec<Value>,
    pub receipt: Option<String>,
}

// Reserve headroom for hook framing in addition to the compact JSON wrapper.
const MAX_PAYLOAD: usize = 64 * 1024 - 256;

#[derive(Debug)]
pub struct OversizedEnvelope;

impl std::fmt::Display for OversizedEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Envelope exceeds the wake payload budget")
    }
}

impl std::error::Error for OversizedEnvelope {}

fn cursor(db: &Connection, group: &str) -> Result<i64> {
    Ok(db
        .query_row(
            "SELECT seq FROM cursors WHERE group_id=?1",
            [group],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn checked_account(tx: &Connection, muse_id: &str) -> Result<Option<i64>> {
    ensure!(!muse_id.is_empty(), "missing Muse identity");
    let account: Option<(String, i64)> = tx
        .query_row("SELECT muse_id,seq FROM account", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    if let Some((muse, seq)) = account {
        ensure!(muse == muse_id, "Muse identity changed");
        Ok(Some(seq))
    } else {
        Ok(None)
    }
}

// Call only after a complete baseline. Incremental updates retire named
// memberships individually without scanning the rest of the local queues.
fn retire_orphans(tx: &Connection) -> Result<()> {
    tx.execute(
        "DELETE FROM small_group_windows
         WHERE group_id NOT IN (SELECT group_id FROM subscriptions)",
        [],
    )?;
    tx.execute(
        "DELETE FROM inbox WHERE group_id NOT IN (SELECT group_id FROM subscriptions)",
        [],
    )?;
    tx.execute(
        "DELETE FROM cursors WHERE group_id NOT IN (SELECT group_id FROM subscriptions)",
        [],
    )?;
    outbox::retire_stale(tx)
}

fn reconcile_member(
    tx: &Connection,
    group: &Membership,
    previous: Option<&str>,
    first: bool,
    head: Option<i64>,
) -> Result<bool> {
    let id = &group.group_id;
    group.validate()?;
    let inherit = previous == Some(group.epoch.as_str())
        || (first && group.epoch == "legacy" && head.is_none());
    if !inherit {
        tx.prepare_cached("DELETE FROM inbox WHERE group_id=?")?
            .execute([id])?;
        tx.prepare_cached("DELETE FROM cursors WHERE group_id=?")?
            .execute([id])?;
    }
    if first && inherit {
        // v0.1 envelopes lack the send-time name. Record the first
        // verified name once without claiming historical accuracy.
        tx.prepare_cached(
            "UPDATE inbox SET envelope=json_set(envelope,'$.group_name',?,
                '$.group_name_source','legacy_snapshot')
             WHERE group_id=? AND json_type(envelope,'$.group_name') IS NULL",
        )?
        .execute(params![group.group_name, id])?;
    }
    let start = head.unwrap_or(group.live_after);
    ensure!(start >= group.live_after, "invalid recovery cursor");
    tx.prepare_cached(
        "INSERT INTO cursors VALUES(?1,?2) ON CONFLICT(group_id)
         DO UPDATE SET seq=excluded.seq WHERE seq<excluded.seq",
    )?
    .execute(params![id, start])?;
    tx.prepare_cached("DELETE FROM inbox WHERE group_id=? AND seq<=?")?
        .execute(params![id, group.live_after])?;
    tx.prepare_cached(
        "INSERT INTO subscriptions VALUES(?1,?2,?3,?4) ON CONFLICT(group_id) DO UPDATE SET
           epoch=excluded.epoch, alias=excluded.alias, notify=excluded.notify
         WHERE epoch!=excluded.epoch OR alias IS NOT excluded.alias OR notify!=excluded.notify",
    )?
    .execute(params![id, group.epoch, group.alias, group.notify])?;
    // The same membership may span several countdowns. A later
    // cycle must not revive a queued or in-flight earlier warning.
    let changed = if let Some(window) = &group.small_group {
        tx.prepare_cached(
            "INSERT INTO small_group_windows VALUES(?1,?2,?3)
             ON CONFLICT(group_id) DO UPDATE SET
               cycle_id=excluded.cycle_id, dissolve_at=excluded.dissolve_at
             WHERE cycle_id!=excluded.cycle_id OR dissolve_at!=excluded.dissolve_at",
        )?
        .execute(params![id, window.cycle_id, window.dissolve_at])?
    } else {
        tx.prepare_cached("DELETE FROM small_group_windows WHERE group_id=?")?
            .execute([id])?
    };
    Ok(changed != 0 && inherit)
}

fn reconcile_events(tx: &Connection, snapshot: Snapshot, mut cursor: i64) -> Result<()> {
    let previous_cursor = cursor;
    for mut ev in snapshot.events {
        let seq = ev["seq"].as_i64().context("missing event sequence")?;
        ensure!(Some(seq) == cursor.checked_add(1), "personal sequence gap");
        cursor = seq;
        if ev["acked"] == true || ev["retired"] == true {
            // Tombstones preserve continuity when restoring on a new VM.
            continue;
        }
        ensure!(
            ev["kind"] == "system" && ev["subtype"].is_string() && ev["msg_id"] == ev["event_id"],
            "invalid personal event"
        );
        ev["scope"] = json!("personal");
        let id = ev["msg_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("missing event ID")?;
        let raw = ev.to_string();
        ensure!(raw.len() + 128 <= MAX_PAYLOAD, OversizedEnvelope);
        tx.execute(
            "INSERT INTO personal_inbox(seq,msg_id,envelope,inflight_since)
             VALUES(?1,?2,?3,(SELECT 0 FROM recovered_claims WHERE seq=?1))",
            params![seq, id, raw],
        )?;
    }
    if cursor != previous_cursor {
        tx.execute("DELETE FROM recovered_claims WHERE seq<=?", [cursor])?;
    }
    tx.execute(
        "INSERT INTO account VALUES(1,?,?) ON CONFLICT(singleton)
         DO UPDATE SET seq=excluded.seq WHERE seq!=excluded.seq",
        params![snapshot.muse_id, cursor],
    )?;
    // Retire both in-flight and newly replayed broadcasts from previous
    // memberships. Never acknowledge them on the worker's behalf.
    tx.execute(
        "DELETE FROM personal_inbox WHERE seq IN
         (SELECT seq FROM personal_state WHERE wake IS NULL)",
        [],
    )?;
    if let Some(ids) = snapshot.pending_action_ids {
        tx.execute(
            "DELETE FROM personal_inbox WHERE seq IN (
                SELECT seq FROM personal_routes WHERE action_id IS NOT NULL
                AND action_id NOT IN (SELECT value FROM json_each(?)))",
            [serde_json::to_string(&ids)?],
        )?;
    }
    // The cursor has already advanced past locally queued notices.
    // After an upgrade the service cannot retire them via later pages.
    if let Some(release) = snapshot.server_version.as_deref()
        && let Ok(version) = Version::parse(release)
    {
        let installed = Version::parse(env!("CARGO_PKG_VERSION"))?;
        let available = version
            .cmp_precedence(&installed)
            .is_gt()
            .then_some(release);
        tx.execute(
            "DELETE FROM personal_inbox
             WHERE json_extract(envelope,'$.subtype')='client_update'
               AND json_extract(envelope,'$.version') IS NOT ?1",
            [available],
        )?;
    }
    Ok(())
}

fn group_counts(db: &Connection, mut response: Value) -> Result<Value> {
    let mut counts = db.prepare(
        "SELECT count(*), count(*) FILTER(WHERE json_extract(envelope,'$.mentioned')=1),
             EXISTS(SELECT 1 FROM personal_delivery WHERE group_id=?1
                   AND recipient_epoch=?2 AND subtype='announcement_changed')
         FROM group_delivery WHERE group_id=?1 AND
             EXISTS(SELECT 1 FROM subscriptions WHERE group_id=?1 AND epoch=?2)",
    )?;
    for group in response["groups"]
        .as_array_mut()
        .context("missing groups")?
    {
        let (unread, mentions, changed): (i64, i64, bool) = counts.query_row(
            params![group["group_id"].as_str(), group["epoch"].as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        group["unread_count"] = json!(unread);
        group["mention_count"] = json!(mentions);
        group["announcement_changed"] = json!(changed);
    }
    Ok(response)
}

impl Inbox {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=FULL;
             PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS identity(
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                origin TEXT NOT NULL, device TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS cursors(group_id TEXT PRIMARY KEY, seq INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS inbox(
                group_id TEXT NOT NULL, seq INTEGER NOT NULL, msg_id TEXT PRIMARY KEY,
                envelope TEXT NOT NULL, enqueued_at INTEGER NOT NULL DEFAULT (unixepoch()),
                inflight_since INTEGER, receipt TEXT, UNIQUE(group_id, seq)
             );
             DROP INDEX IF EXISTS inbox_order;
             CREATE TABLE IF NOT EXISTS account(
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                muse_id TEXT NOT NULL, seq INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS subscriptions(
                group_id TEXT PRIMARY KEY, epoch TEXT NOT NULL,
                alias TEXT, notify TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS small_group_windows(
                group_id TEXT PRIMARY KEY, cycle_id TEXT NOT NULL,
                dissolve_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS personal_inbox(
                seq INTEGER PRIMARY KEY, msg_id TEXT NOT NULL UNIQUE,
                envelope TEXT NOT NULL, enqueued_at INTEGER NOT NULL DEFAULT (unixepoch()),
                inflight_since INTEGER, receipt TEXT
             );
             CREATE INDEX IF NOT EXISTS personal_by_type_group ON personal_inbox(
                 json_extract(envelope,'$.subtype'),json_extract(envelope,'$.group_id'),
                 json_extract(envelope,'$.recipient_epoch')
             );
             CREATE TABLE IF NOT EXISTS event_ack_outbox(
                operation_id TEXT PRIMARY KEY, event_ids TEXT NOT NULL
             );
             -- File completions share the batch lease but have no cloud cursor.
             CREATE TABLE IF NOT EXISTS file_events(
                msg_id TEXT PRIMARY KEY, envelope TEXT NOT NULL,
                enqueued_at INTEGER NOT NULL DEFAULT (unixepoch()),
                inflight_since INTEGER, receipt TEXT
             );
             -- Remember claims across a device rotation without retaining
             -- stale personal content. The replay cursor retires these rows.
             CREATE TABLE IF NOT EXISTS recovered_claims(seq INTEGER PRIMARY KEY);
             -- A local deadline can precede a delayed directory refresh.
             -- Hide affected messages without deleting them until reconciliation.
             CREATE TEMP VIEW expired_groups AS
             SELECT group_id FROM small_group_windows WHERE dissolve_at<=unixepoch();
             CREATE TEMP VIEW group_delivery AS
             SELECT i.rowid AS position,i.* FROM inbox i
             WHERE NOT EXISTS (SELECT 1 FROM expired_groups w WHERE w.group_id=i.group_id);

             -- Results also carry business IDs. Only the original decision
             -- notices should disappear when their action is no longer pending.
             -- A transfer of ownership reissues reviews at a new version.
             CREATE TEMP VIEW personal_routes AS
             SELECT p.*, json_extract(envelope,'$.subtype') AS subtype,
                 json_extract(envelope,'$.group_id') AS group_id,
                 json_extract(envelope,'$.recipient_epoch') AS recipient_epoch,
                 CASE json_extract(envelope,'$.subtype')
                   WHEN 'group_invite' THEN json_extract(envelope,'$.invite_id')
                   WHEN 'invite_review' THEN json_extract(envelope,'$.invite_id')||':'||json_extract(envelope,'$.version')
                   WHEN 'join_request' THEN json_extract(envelope,'$.application_id')||':'||json_extract(envelope,'$.version')
                   WHEN 'transfer_request' THEN json_extract(envelope,'$.transfer_id')
                   WHEN 'connect_request' THEN json_extract(envelope,'$.request_id')
                 END AS action_id
             FROM personal_inbox p;
             -- NULL wake retires obsolete events. A muted, still authorized
             -- broadcast has wake=0. A current dissolution warning is personal.
             CREATE TEMP VIEW personal_state AS
             WITH scoped AS (
               SELECT p.*,
                 CASE
                   WHEN p.action_id IS NOT NULL THEN p.subtype!='group_invite'
                   WHEN p.subtype IN ('member_removed','member_left')
                     AND json_extract(p.envelope,'$.muse_id')=a.muse_id THEN 0
                   WHEN p.subtype='owner_changed'
                     AND a.muse_id IN (json_extract(p.envelope,'$.initiator'),
                                       json_extract(p.envelope,'$.target_muse_id')) THEN 0
                   ELSE p.subtype IN (
                      'member_joined','member_removed','member_left','owner_changed',
                      'announcement_changed','group_renamed','group_updated','small_group_warning')
                 END AS member_only
               FROM personal_routes p JOIN account a ON a.singleton=1)
             SELECT p.*,
                 CASE
                   WHEN NOT p.member_only THEN 1
                   WHEN s.group_id IS NULL THEN NULL
                   WHEN p.action_id IS NOT NULL THEN 1
                   WHEN p.subtype='small_group_warning' THEN
                     CASE WHEN EXISTS (
                       SELECT 1 FROM small_group_windows w WHERE w.group_id=s.group_id
                         AND w.cycle_id=json_extract(p.envelope,'$.cycle_id')
                         AND w.dissolve_at=json_extract(p.envelope,'$.dissolve_at')
                     ) THEN 1 END
                   ELSE s.notify='all'
                 END AS wake
             FROM scoped p
             LEFT JOIN subscriptions s ON s.group_id=p.group_id
               AND (p.recipient_epoch=s.epoch OR (p.action_id IS NOT NULL AND p.recipient_epoch IS NULL));
             CREATE TEMP VIEW personal_delivery AS
             SELECT p.* FROM personal_state p
             WHERE p.wake IS NOT NULL
               AND (p.action_id IS NULL OR json_extract(p.envelope,'$.expires_at')>unixepoch())
               AND (NOT p.member_only OR NOT EXISTS (
                    SELECT 1 FROM expired_groups w WHERE w.group_id=p.group_id));",
        )?;
        outbox::init(&db)?;
        directory::init(&db)?;
        let has_receipt: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('inbox') WHERE name='receipt')",
            [],
            |row| row.get(0),
        )?;
        if !has_receipt {
            db.execute("ALTER TABLE inbox ADD COLUMN receipt TEXT", [])?;
        }
        Ok(Self(Arc::new(Mutex::new(db))))
    }

    // Never reinterpret an existing queue under a new origin or signing key.
    pub async fn bind_identity(&self, origin: String, device: String) -> Result<()> {
        self.with(move |db| {
            let tx = db.transaction()?;
            let previous: Option<(String, String)> = tx
                .query_row(
                    "SELECT origin,device FROM identity WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((old_origin, old_device)) = previous {
                ensure!(
                    old_origin == origin && old_device == device,
                    Msg::WrongQueue.text()
                );
            } else {
                let empty: bool = tx.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM cursors) AND NOT EXISTS(SELECT 1 FROM inbox)
                        AND NOT EXISTS(SELECT 1 FROM account)
                        AND NOT EXISTS(SELECT 1 FROM directory_state)
                        AND NOT EXISTS(SELECT 1 FROM personal_inbox)
                        AND NOT EXISTS(SELECT 1 FROM file_events)
                        AND NOT EXISTS(SELECT 1 FROM recovered_claims)
                        AND NOT EXISTS(SELECT 1 FROM post_outbox)
                        AND NOT EXISTS(SELECT 1 FROM event_ack_outbox)",
                    [],
                    |row| row.get(0),
                )?;
                ensure!(empty, Msg::UnboundQueue.text());
                tx.execute(
                    "INSERT INTO identity VALUES(1,?1,?2)",
                    params![origin, device],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn recovery_source(&self, origin: String) -> Result<(String, String)> {
        self.with(move |db| {
            db.query_row(
                "SELECT i.device,a.muse_id FROM identity i JOIN account a USING(singleton)
                 WHERE i.origin=?",
                [origin],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .context(Msg::MissingSnapshot.text())
        })
        .await
    }

    // Called only under the exclusive daemon lock after authenticated
    // recovery_check proves same account and revocation of the previous key.
    pub async fn recover_identity(
        &self,
        origin: String,
        previous: String,
        next: String,
        muse: String,
    ) -> Result<()> {
        self.with(move |db| {
            let tx = db.transaction()?;
            ensure!(previous != next, Msg::DeviceBound.text());
            ensure!(
                tx.execute(
                    "UPDATE identity SET device=? WHERE origin=? AND device=?
                 AND EXISTS(SELECT 1 FROM account WHERE muse_id=?)
                 AND NOT EXISTS(SELECT 1 FROM event_ack_outbox)",
                    params![next, origin, previous, muse],
                )? == 1,
                Msg::SnapshotChanged.text()
            );
            // Replay only notifications not already acknowledged at the service.
            // Keep live cursors and group rows for the normal epoch reconciliation.
            tx.execute(
                "INSERT OR IGNORE INTO recovered_claims
                SELECT seq FROM personal_inbox WHERE inflight_since IS NOT NULL",
                [],
            )?;
            tx.execute("DELETE FROM personal_inbox", [])?;
            tx.execute(
                "UPDATE file_events SET inflight_since=0, receipt=NULL
                WHERE inflight_since IS NOT NULL",
                [],
            )?;
            tx.execute("UPDATE account SET seq=0", [])?;
            // Zero denotes an expired claim. Only never-claimed rows may
            // still accept the legacy ID-only ACK on their first delivery.
            tx.execute(
                "UPDATE inbox SET inflight_since=0,receipt=NULL
                WHERE inflight_since IS NOT NULL",
                [],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn with<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // Queue concurrent readers and writers before entering Tokio's
        // blocking pool. At most one thread can use this SQLite connection.
        let mut guard = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || op(&mut guard)).await?
    }

    pub async fn cursor(&self, group: &str) -> Result<i64> {
        let group = group.to_owned();
        self.with(move |db| cursor(db, &group)).await
    }

    pub async fn personal_cursor(&self) -> Result<Option<i64>> {
        self.with(|db| {
            Ok(db
                .query_row("SELECT seq FROM account", [], |row| row.get(0))
                .optional()?)
        })
        .await
    }

    // Only v0.1 legacy memberships may inherit a cursor without an epoch.
    pub async fn has_legacy_cursor(&self, group: &str) -> Result<bool> {
        let group = group.to_owned();
        self.with(move |db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM cursors WHERE group_id=?)",
                [group],
                |row| row.get(0),
            )?)
        })
        .await
    }

    // Change membership and fence the old sockets in the same transaction.
    // Any already scheduled enqueue either gets purged here or sees the new epoch.
    pub async fn reconcile(
        &self,
        mut snapshot: Snapshot,
        heads: HashMap<String, i64>,
    ) -> Result<Vec<String>> {
        self.with(move |db| {
            let tx = db.transaction()?;
            let cursor = checked_account(&tx, &snapshot.muse_id)?;
            // A legacy sync is a complete replacement. Its response may be
            // compact, so the next paged sync must rebuild the profile cache.
            directory::forget(&tx)?;
            tx.execute("DELETE FROM directory_profiles", [])?;
            let mut old: HashMap<String, String> = tx
                .prepare("SELECT group_id,epoch FROM subscriptions")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut changed_windows = Vec::new();
            for group in std::mem::take(&mut snapshot.groups) {
                let id = &group.group_id;
                let previous = old.remove(id);
                if reconcile_member(
                    &tx,
                    &group,
                    previous.as_deref(),
                    cursor.is_none(),
                    heads.get(id).copied(),
                )? {
                    changed_windows.push(group.group_id);
                }
            }
            for id in old.keys() {
                tx.execute("DELETE FROM subscriptions WHERE group_id=?", [id])?;
            }
            retire_orphans(&tx)?;
            reconcile_events(&tx, snapshot, cursor.unwrap_or(0))?;
            tx.commit()?;
            Ok(changed_windows)
        })
        .await
    }

    pub async fn group_counts(&self, response: Value) -> Result<Value> {
        self.with(move |db| group_counts(db, response)).await
    }

    #[cfg(test)]
    pub async fn enqueue(&self, group: &str, msg: Value) -> Result<i64> {
        self.store(group, None, [msg]).await
    }

    pub async fn enqueue_live(&self, group: &str, epoch: &str, msg: Value) -> Result<i64> {
        self.store(group, Some(epoch.to_owned()), [msg]).await
    }

    pub async fn enqueue_page(&self, group: &str, epoch: &str, messages: Vec<Value>) -> Result<()> {
        if !messages.is_empty() {
            self.store(group, Some(epoch.to_owned()), messages).await?;
        }
        Ok(())
    }

    // A WSS frame or an entire HTTPS page shares one transaction with its
    // cursor. A concurrent transport may already have committed a prefix.
    async fn store(
        &self,
        group: &str,
        epoch: Option<String>,
        messages: impl IntoIterator<Item = Value> + Send + 'static,
    ) -> Result<i64> {
        let group = group.to_owned();
        self.with(move |db| {
            let tx = db.transaction()?;
            if let Some(epoch) = &epoch {
                let current: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM subscriptions WHERE group_id=? AND epoch=?)",
                    params![group,epoch], |row| row.get(0))?;
                ensure!(current, "membership changed");
            }
            let previous = cursor(&tx, &group)?;
            let mut head = previous;
            {
                let mut insert = tx.prepare_cached(
                    "INSERT INTO inbox(group_id,seq,msg_id,envelope) VALUES(?1,?2,?3,?4)",
                )?;
                for msg in messages {
                    ensure!(msg["group_id"] == group, "wrong group");
                    if let Some(epoch) = epoch.as_deref() {
                        ensure!(msg["epoch"] == epoch && msg["delivery"] == "realtime", "invalid delivery");
                    }
                    let id = msg["msg_id"].as_str().filter(|v| !v.is_empty()).context("invalid msg_id")?;
                    let seq = msg["seq"].as_i64().filter(|v| *v > 0).context("invalid seq")?;
                    if seq <= previous {
                        continue;
                    }
                    ensure!(head.checked_add(1) == Some(seq), "non-contiguous sequence");
                    insert.execute(params![group, seq, id, msg.to_string()])?;
                    head = seq;
                }
            }
            if head != previous {
                tx.execute("INSERT INTO cursors VALUES(?1,?2) ON CONFLICT(group_id) DO UPDATE SET seq=excluded.seq",
                    params![group,head])?;
            }
            tx.commit()?;
            Ok(head)
        }).await
    }

    #[cfg(test)]
    pub async fn pull(
        &self,
        group: Option<String>,
        limit: usize,
        receipt: Option<String>,
    ) -> Result<Vec<Value>> {
        Ok(self
            .claim(group, limit, receipt, Filter::default())
            .await?
            .messages)
    }

    // NULL = never claimed. A retry must get a fresh ticket even when a
    // legacy caller omitted with_receipt. Decide this in the same transaction
    // as the lease, and return the actual ticket to the socket.
    pub async fn claim(
        &self,
        group: Option<String>,
        limit: usize,
        receipt: Option<String>,
        filter: Filter,
    ) -> Result<Batch> {
        self.with(move |db| {
            ensure!(!(filter.personal_only && group.is_some()), "conflicting inbox scopes");
            let tx = db.transaction()?;
            let mut messages = Vec::new();
            let legacy = receipt.is_none();
            let mut receipt = receipt;
            {
                // Keep the filtered query indexable by (group_id,seq). The
                // optional filter expressed as an OR forces a full inbox scan.
                let scope = if group.is_some() { "AND i.group_id=?1" } else { "" };
                let mut statement = tx.prepare_cached(
                    &format!("WITH available AS (
                        SELECT i.envelope, i.enqueued_at, i.position,
                               i.inflight_since IS NOT NULL AS retry, s.alias, s.epoch, CASE s.notify
                                 WHEN 'mute' THEN 0
                                 WHEN 'mentions' THEN (coalesce(json_extract(i.envelope,'$.mentioned'),0)
                                             OR coalesce(json_extract(i.envelope,'$.replied_to_me'),0))
                                 ELSE 1 END AS wake
                        FROM group_delivery i LEFT JOIN subscriptions s USING(group_id)
                        WHERE NOT ?3 {scope}
                        AND (i.inflight_since IS NULL OR i.inflight_since <= unixepoch()-120)
                        UNION ALL
                        SELECT p.envelope,p.enqueued_at,p.seq,p.inflight_since IS NOT NULL,NULL,NULL,p.wake
                        FROM personal_delivery p WHERE ?1 IS NULL
                        AND (p.inflight_since IS NULL OR p.inflight_since<=unixepoch()-120)
                        UNION ALL
                        SELECT envelope,enqueued_at,rowid,inflight_since IS NOT NULL,NULL,NULL,1
                        FROM file_events WHERE ?1 IS NULL AND NOT ?3
                        AND (inflight_since IS NULL OR inflight_since<=unixepoch()-120)
                    ) SELECT envelope,alias,epoch,wake,retry FROM available WHERE NOT ?4 OR wake
                      ORDER BY CASE WHEN ?5 THEN retry ELSE 0 END, enqueued_at,position LIMIT ?2"),
                )?;
                let mut rows = statement.query(params![group, limit.min(50),filter.personal_only,filter.wake_only,legacy])?;
                let mut wrapper = serde_json::json!({"messages":[],"count":50});
                if let Some(id) = &receipt {
                    wrapper["receipt"] = Value::String(id.clone());
                }
                let mut bytes = wrapper.to_string().len();
                while let Some(row) = rows.next()? {
                    if receipt.is_none() && row.get::<_, bool>(4)? {
                        // Keep fresh legacy deliveries in their own batch.
                        // An unhandled retry cannot block newer messages.
                        if !messages.is_empty() {
                            break;
                        }
                        let ticket = uuid::Uuid::new_v4().to_string();
                        wrapper["receipt"] = Value::String(ticket.clone());
                        bytes = wrapper.to_string().len();
                        receipt = Some(ticket);
                    }
                    let raw: String = row.get(0)?;
                    let mut msg: Value = serde_json::from_str(&raw)?;
                    let epoch = row.get::<_,Option<String>>(2)?;
                    if epoch.is_some() || msg["scope"] == "personal" {
                        msg["notify"] = json!(row.get::<_,bool>(3)?);
                    }
                    if let Some(epoch) = epoch {
                        msg["alias"] = json!(row.get::<_,Option<String>>(1)?);
                        msg["epoch"] = json!(epoch);
                        msg["delivery"] = json!("realtime");
                    }
                    bytes += msg.to_string().len() + usize::from(!messages.is_empty());
                    if bytes > MAX_PAYLOAD {
                        ensure!(!messages.is_empty(), OversizedEnvelope);
                        break;
                    }
                    messages.push(msg);
                }
            }
            for msg in &messages {
                let sql = if msg["scope"] == "personal" {
                    "UPDATE personal_inbox SET inflight_since=unixepoch(), receipt=?2 WHERE msg_id=?1"
                } else if msg["scope"] == "local" {
                    "UPDATE file_events SET inflight_since=unixepoch(), receipt=?2 WHERE msg_id=?1"
                } else {
                    "UPDATE inbox SET inflight_since=unixepoch(), receipt=?2 WHERE msg_id=?1"
                };
                ensure!(tx.execute(
                    sql,
                    params![
                        msg["msg_id"]
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("missing msg_id"))?,
                        receipt
                    ],
                )? == 1, "unknown message");
            }
            tx.commit()?;
            Ok(Batch { messages, receipt })
        })
        .await
    }

    pub async fn ack(&self, ids: Vec<String>, receipt: Option<String>) -> Result<usize> {
        self.with(move |db| {
            ensure!(ids.len() <= 50, "ACK exceeds batch size");
            let tx = db.transaction()?;
            let mut count = 0;
            let mut event_ids = Vec::new();
            for id in ids {
                count += tx.execute(
                    "DELETE FROM inbox WHERE rowid=(SELECT position FROM group_delivery
                       WHERE msg_id=?1 AND inflight_since > unixepoch()-120 AND receipt IS ?2)",
                    params![id,receipt],
                )?;
                count += tx.execute(
                    "DELETE FROM file_events WHERE msg_id=?1 AND inflight_since > unixepoch()-120 AND receipt IS ?2",
                    params![id,receipt],
                )?;
                if tx.execute(
                    "DELETE FROM personal_inbox WHERE seq=(
                       SELECT seq FROM personal_delivery WHERE msg_id=?1
                         AND inflight_since > unixepoch()-120 AND receipt IS ?2)",
                    params![id,receipt],
                )? == 1 {
                    event_ids.push(id);
                    count += 1;
                }
            }
            if !event_ids.is_empty() {
                // Local deletion and a durable, replayable cloud acknowledgement
                // form one commit. A network loss can never create a new decision.
                tx.execute("INSERT INTO event_ack_outbox VALUES(?,?)",
                    params![uuid::Uuid::new_v4().to_string(),serde_json::to_string(&event_ids)?])?;
            }
            tx.commit()?;
            Ok(count)
        })
        .await
    }

    pub async fn next_ack(&self) -> Result<Option<Value>> {
        self.with(|db| {
            let item: Option<(String, String)> = db
                .query_row(
                    "SELECT operation_id,event_ids FROM event_ack_outbox ORDER BY rowid LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            item.map(|(id, raw)| {
                Ok(json!({"op":"event_ack","operation_id":id,
                "event_ids":serde_json::from_str::<Vec<String>>(&raw)?}))
            })
            .transpose()
        })
        .await
    }

    pub async fn confirm_ack(&self, id: String) -> Result<()> {
        self.with(move |db| {
            db.execute("DELETE FROM event_ack_outbox WHERE operation_id=?", [id])?;
            Ok(())
        })
        .await
    }

    pub async fn count(&self, group: Option<String>) -> Result<usize> {
        self.with(move |db| {
            let count = |row: &rusqlite::Row<'_>| row.get(0);
            Ok(match group {
                Some(id) => db.query_row(
                    "SELECT count(*) FROM group_delivery WHERE group_id=?",
                    [id],
                    count,
                )?,
                None => db.query_row(
                    "SELECT (SELECT count(*) FROM group_delivery)
                          + (SELECT count(*) FROM personal_delivery)
                          + (SELECT count(*) FROM file_events)",
                    [],
                    count,
                )?,
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(groups: Value, events: Value) -> Snapshot {
        serde_json::from_value(json!({
            "muse_id":"m","groups":groups,"events":events,"more":false
        }))
        .unwrap()
    }

    fn event(seq: u64) -> Value {
        let id = format!("event-{seq}");
        json!({"seq":seq,"event_id":id,"msg_id":id,"kind":"system","subtype":"invite",
            "group_id":"a"})
    }

    fn member(epoch: &str, live: u64, notify: &str) -> Value {
        json!([{"group_id":"a","group_name":"shared","epoch":epoch,"notify":notify,"alias":"private","live_after":live}])
    }

    fn live(epoch: &str, n: u64) -> Value {
        json!({"group_id":"a","msg_id":format!("msg-{n}"),"seq":n,"delivery":"realtime",
            "epoch":epoch,"mentioned":n == 3,"replied_to_me":n == 4})
    }

    #[tokio::test]
    async fn page_commits_with_cursor_or_rolls_back_and_accepts_a_socket_prefix() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        db.reconcile(snapshot(member("e", 0, "all"), json!([])), HashMap::new())
            .await?;
        let mut conflicting = live("e", 2);
        conflicting["msg_id"] = json!("msg-1");
        assert!(
            db.enqueue_page("a", "e", vec![live("e", 1), conflicting])
                .await
                .is_err()
        );
        assert_eq!(db.cursor("a").await?, 0);
        assert_eq!(db.count(None).await?, 0);

        db.enqueue_live("a", "e", live("e", 1)).await?;
        let page = (1..=128).map(|seq| live("e", seq)).collect();
        db.enqueue_page("a", "e", page).await?;
        assert_eq!(db.enqueue_live("a", "e", live("e", 2)).await?, 128);
        assert_eq!(db.cursor("a").await?, 128);
        assert_eq!(db.count(None).await?, 128);
        Ok(())
    }

    fn small_group(epoch: &str, cycle: &str, end: i64) -> Value {
        let mut groups = member(epoch, 0, "mute");
        groups[0]["member_count"] = json!(2);
        groups[0]["small_group"] = json!({
            "cycle_id":cycle, "started_at":end-432000, "warn_at":end-259200, "dissolve_at":end
        });
        groups
    }

    fn warning(seq: u64, epoch: &str, cycle: &str, end: i64) -> Value {
        let mut ev = event(seq);
        ev["subtype"] = json!("small_group_warning");
        ev["recipient_epoch"] = json!(epoch);
        ev["cycle_id"] = json!(cycle);
        ev["dissolve_at"] = json!(end);
        ev["min_members"] = json!(3);
        ev["text"] = json!("Reach 3 members before the deadline.");
        ev
    }

    #[tokio::test]
    async fn small_group_warning_wakes_muted_members_and_retires_on_recovery() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("inbox");
        let db = Inbox::open(&path)?;
        let end = 4_000_000_000;
        let group = small_group("e", "first", end);
        let notice = warning(1, "e", "first", end);
        db.reconcile(snapshot(group.clone(), json!([notice])), HashMap::new())
            .await?;
        let info = db.group_counts(json!({"groups":group})).await?;
        assert_eq!(info["groups"][0]["small_group"], group[0]["small_group"]);
        assert_eq!(info["groups"][0]["member_count"], 2);
        drop(db);
        let db = Inbox::open(&path)?;
        let wake = Filter {
            personal_only: true,
            wake_only: true,
        };
        let batch = db.claim(None, 1, Some("old".into()), wake).await?;
        assert_eq!(batch.messages.len(), 1);
        let message = &batch.messages[0];
        assert_eq!(message["notify"], true);
        assert_eq!(message["scope"], "personal");
        assert_eq!(message["text"], notice["text"]);
        assert_eq!(message["dissolve_at"], end);
        assert_eq!(message["min_members"], 3);
        let mut restored = member("e", 0, "mute");
        restored[0]["member_count"] = json!(3);
        restored[0]["small_group"] = Value::Null;
        db.reconcile(snapshot(restored, json!([])), HashMap::new())
            .await?;
        assert_eq!(db.count(None).await?, 0);
        assert_eq!(db.ack(vec!["event-1".into()], batch.receipt).await?, 0);
        assert!(db.next_ack().await?.is_none());
        assert_eq!(db.personal_cursor().await?, Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn small_group_cycles_are_independent_of_membership_and_deadline() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let end = 4_000_000_000;
        db.reconcile(
            snapshot(
                small_group("e", "first", end),
                json!([warning(1, "e", "first", end)]),
            ),
            HashMap::new(),
        )
        .await?;
        // Offline during a recovery and another drop, even within one second.
        db.reconcile(
            snapshot(
                small_group("e", "second", end),
                json!([
                    warning(2, "e", "second", end),
                    warning(3, "old-membership", "second", end),
                    warning(4, "e", "second", end + 1)
                ]),
            ),
            HashMap::new(),
        )
        .await?;
        let claimed = db.pull(None, 50, Some("batch".into())).await?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0]["msg_id"], "event-2");
        db.reconcile(
            snapshot(
                small_group("new", "second", end),
                json!([warning(5, "new", "second", end)]),
            ),
            HashMap::new(),
        )
        .await?;
        assert_eq!(
            db.ack(vec!["event-2".into()], Some("batch".into())).await?,
            0
        );
        assert_eq!(db.count(None).await?, 1);
        let mut dissolved = event(6);
        dissolved["subtype"] = json!("group_dissolved");
        dissolved["recipient_epoch"] = json!("new");
        dissolved["reason"] = json!("low_membership");
        db.reconcile(snapshot(json!([]), json!([dissolved])), HashMap::new())
            .await?;
        assert_eq!(db.personal_cursor().await?, Some(6));
        let remaining = db.pull(None, 50, Some("notice".into())).await?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["reason"], "low_membership");
        assert_eq!(
            db.ack(
                vec!["event-5".into(), "event-6".into()],
                Some("notice".into())
            )
            .await?,
            1
        );
        assert_eq!(
            db.next_ack().await?.unwrap()["event_ids"],
            json!(["event-6"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn small_group_deadline_suppresses_unread_wake_and_late_ack_without_sync() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let end = 4_000_000_000;
        db.reconcile(
            snapshot(
                small_group("e", "cycle", end),
                json!([warning(1, "e", "cycle", end)]),
            ),
            HashMap::new(),
        )
        .await?;
        assert_eq!(db.pull(None, 1, Some("old".into())).await?.len(), 1);
        db.with(|db| {
            db.execute_batch(
                "UPDATE small_group_windows SET dissolve_at=unixepoch();
                 UPDATE personal_inbox SET envelope=json_set(envelope,'$.dissolve_at',
                     (SELECT dissolve_at FROM small_group_windows WHERE group_id='a'));",
            )?;
            Ok(())
        })
        .await?;
        assert_eq!(db.ack(vec!["event-1".into()], Some("old".into())).await?, 0);
        assert!(db.next_ack().await?.is_none());
        assert_eq!(db.count(None).await?, 0);
        db.with(|db| {
            db.execute("UPDATE personal_inbox SET inflight_since=0", [])?;
            Ok(())
        })
        .await?;
        assert!(db.pull(None, 1, None).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn personal_only_leaves_local_file_completions_for_the_hook() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        db.reconcile(snapshot(json!([]), json!([event(1)])), HashMap::new())
            .await?;
        db.with(|db| {
            let item = json!({"kind":"system","scope":"local","msg_id":"local_1",
                "event_id":"local_1","subtype":"download_done","notify":true});
            db.execute(
                "INSERT INTO file_events(msg_id,envelope,enqueued_at) VALUES('local_1',?,0)",
                [item.to_string()],
            )?;
            Ok(())
        })
        .await?;
        let personal = db
            .claim(
                None,
                1,
                Some("personal".into()),
                Filter {
                    personal_only: true,
                    wake_only: true,
                },
            )
            .await?;
        assert_eq!(personal.messages[0]["msg_id"], "event-1");
        let local = db.pull(None, 1, Some("local".into())).await?;
        assert_eq!(local[0]["scope"], "local");
        let both = vec!["event-1".to_owned(), "local_1".to_owned()];
        assert_eq!(db.ack(both.clone(), personal.receipt).await?, 1);
        assert_eq!(db.ack(both, Some("local".into())).await?, 1);
        assert_eq!(
            db.next_ack().await?.unwrap()["event_ids"],
            json!(["event-1"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn elapsed_window_pauses_chat_and_broadcasts_until_directory_reconciles() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let mut group = small_group("e", "cycle", 4_000_000_000);
        group[0]["notify"] = json!("all");
        let mut notice = event(1);
        notice["subtype"] = json!("announcement_changed");
        notice["recipient_epoch"] = json!("e");
        db.reconcile(snapshot(group.clone(), json!([notice])), HashMap::new())
            .await?;
        db.enqueue_live("a", "e", live("e", 1)).await?;
        let batch = db
            .claim(None, 50, Some("before".into()), Filter::default())
            .await?;
        assert_eq!(batch.messages.len(), 2);
        db.enqueue_live("a", "e", live("e", 2)).await?;
        db.with(|db| {
            db.execute("UPDATE small_group_windows SET dissolve_at=unixepoch()", [])?;
            Ok(())
        })
        .await?;
        assert_eq!(db.count(None).await?, 0);
        assert_eq!(db.count(Some("a".into())).await?, 0);
        assert!(db.pull(None, 50, None).await?.is_empty());
        let counts = db.group_counts(json!({"groups":group})).await?;
        assert_eq!(counts["groups"][0]["unread_count"], 0);
        assert_eq!(counts["groups"][0]["announcement_changed"], false);
        assert_eq!(
            db.ack(vec!["msg-1".into(), "event-1".into()], batch.receipt)
                .await?,
            0
        );
        assert!(db.next_ack().await?.is_none());
        // The third member arrived on time but the directory was delayed.
        // The cached deadline must not delete unread items or skip a cursor.
        db.reconcile(snapshot(member("e", 0, "all"), json!([])), HashMap::new())
            .await?;
        assert_eq!(db.count(None).await?, 3);
        assert_eq!(db.pull(None, 50, None).await?[0]["msg_id"], "msg-2");
        db.reconcile(snapshot(json!([]), json!([])), HashMap::new())
            .await?;
        assert_eq!(db.count(None).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn review_handoff_retires_obsolete_versions_without_consuming_invitations() -> Result<()>
    {
        let db = Inbox::open(Path::new(":memory:"))?;
        let notice = |seq, subtype: &str, version| {
            let mut ev = event(seq);
            ev["subtype"] = json!(subtype);
            ev["expires_at"] = json!(4_000_000_000_i64);
            ev["version"] = json!(version);
            match subtype {
                "group_invite" => {
                    ev["group_id"] = json!("outside");
                    ev["invite_id"] = json!("direct");
                }
                "invite_review" => ev["invite_id"] = json!("review"),
                "join_request" => {
                    ev["application_id"] = json!("application");
                    ev["invite_id"] = json!("review");
                }
                _ => ev["transfer_id"] = json!("transfer"),
            }
            ev
        };
        let group = member("e", 0, "mute");
        let mut page = snapshot(
            group.clone(),
            json!([
                notice(1, "group_invite", 1),
                notice(2, "invite_review", 1),
                notice(3, "join_request", 1),
                notice(4, "transfer_request", 1)
            ]),
        );
        page.pending_action_ids = Some(vec![
            "direct".into(),
            "review:1".into(),
            "application:1".into(),
            "transfer".into(),
        ]);
        db.reconcile(page, HashMap::new()).await?;
        let first = db.pull(None, 50, Some("before".into())).await?;
        assert_eq!(first.len(), 4);

        let mut page = snapshot(
            group,
            json!([
                notice(5, "invite_review", 3),
                notice(6, "join_request", 3),
                notice(7, "transfer_result", 2)
            ]),
        );
        page.pending_action_ids = Some(vec![
            "direct".into(),
            "review:3".into(),
            "application:3".into(),
        ]);
        db.reconcile(page, HashMap::new()).await?;
        assert_eq!(db.count(None).await?, 4);
        let old = vec!["event-2".into(), "event-3".into(), "event-4".into()];
        assert_eq!(db.ack(old, Some("before".into())).await?, 0);
        assert!(db.next_ack().await?.is_none());
        let mut page = snapshot(json!([]), json!([]));
        page.pending_action_ids = Some(vec!["direct".into()]);
        db.reconcile(page, HashMap::new()).await?;
        assert_eq!(db.count(None).await?, 2);
        assert_eq!(
            db.ack(vec!["event-1".into()], Some("before".into()))
                .await?,
            1
        );
        assert_eq!(
            db.pull(None, 50, None).await?[0]["subtype"],
            "transfer_result"
        );
        Ok(())
    }

    #[tokio::test]
    async fn connect_request_rechecks_pending_set_epoch_and_deadline_before_ack() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("inbox");
        let db = Inbox::open(&path)?;
        let group = member("current", 0, "mute");
        let request = |seq: u64, epoch: Option<&str>| {
            let mut item = event(seq);
            item["subtype"] = json!("connect_request");
            item["request_id"] = json!(format!("req-{seq}"));
            item["expires_at"] = json!(4_000_000_000_i64);
            if let Some(epoch) = epoch {
                item["recipient_epoch"] = json!(epoch);
            }
            item
        };
        let mut result = request(4, Some("old"));
        result["subtype"] = json!("connect_result");
        result["expires_at"] = json!(0);
        // Older servers have neither a pending set nor recipient epochs.
        db.reconcile(
            snapshot(group.clone(), json!([request(1, None)])),
            HashMap::new(),
        )
        .await?;
        assert_eq!(db.count(None).await?, 1);
        let mut page = snapshot(
            group.clone(),
            json!([
                request(2, Some("old")),
                request(3, Some("current")),
                result,
                request(5, Some("current")),
                request(6, None)
            ]),
        );
        page.pending_action_ids = Some(vec![
            "req-1".into(),
            "req-2".into(),
            "req-3".into(),
            "req-6".into(),
        ]);
        db.reconcile(page, HashMap::new()).await?;
        let batch = db
            .claim(
                None,
                50,
                Some("original".into()),
                Filter {
                    personal_only: true,
                    wake_only: true,
                },
            )
            .await?;
        let ids = batch
            .messages
            .iter()
            .map(|e| e["msg_id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["event-1", "event-3", "event-4", "event-6"]);
        drop(db);

        let db = Inbox::open(&path)?;
        let mut page = snapshot(group, json!([]));
        page.pending_action_ids = Some(vec!["req-3".into(), "req-6".into()]);
        db.reconcile(page, HashMap::new()).await?;
        assert_eq!(db.count(None).await?, 3);
        db.with(|db| {
            db.execute("UPDATE personal_inbox SET envelope=json_set(envelope,'$.expires_at',unixepoch()) WHERE seq=3", [])?;
            Ok(())
        }).await?;
        assert_eq!(db.count(None).await?, 2);
        assert_eq!(
            db.ack(
                vec!["event-1".into(), "event-3".into()],
                batch.receipt.clone()
            )
            .await?,
            0
        );
        assert!(db.next_ack().await?.is_none());
        let mut page = snapshot(member("current", 0, "all"), json!([]));
        page.pending_action_ids = Some(vec![]);
        db.reconcile(page, HashMap::new()).await?;
        assert_eq!(db.count(None).await?, 1);
        db.reconcile(snapshot(json!([]), json!([])), HashMap::new())
            .await?;
        assert_eq!(
            db.ack(vec!["event-4".into(), "event-6".into()], batch.receipt)
                .await?,
            1
        );
        assert_eq!(
            db.next_ack().await?.unwrap()["event_ids"],
            json!(["event-4"])
        );
        assert_eq!(db.personal_cursor().await?, Some(6));
        Ok(())
    }

    #[tokio::test]
    async fn upgraded_daemon_retires_stored_notices_without_acknowledging_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inbox");
        let db = Inbox::open(&path)?;
        let installed = env!("CARGO_PKG_VERSION");
        let notice = |seq: u64, version: &str| {
            let mut e = event(seq);
            e["subtype"] = json!("client_update");
            e["version"] = json!(version);
            e
        };
        // Simulate a previous daemon which committed and claimed the notice
        // before upgrading, with a separate personal ACK still queued.
        db.reconcile(
            snapshot(json!([]), json!([notice(1, installed), event(2), event(3)])),
            HashMap::new(),
        )
        .await?;
        db.pull(None, 2, Some("old".into())).await?;
        assert_eq!(db.ack(vec!["event-2".into()], Some("old".into())).await?, 1);
        let pending_ack = db.next_ack().await?.context("queued ACK")?;
        drop(db);

        let db = Inbox::open(&path)?;
        let page = |version: &str, events: Value| {
            let mut page = snapshot(json!([]), events);
            page.server_version = Some(version.into());
            page
        };
        db.reconcile(page(installed, json!([])), HashMap::new())
            .await?;
        assert_eq!(db.count(None).await?, 1);
        assert_eq!(db.personal_cursor().await?, Some(3));
        assert_eq!(db.ack(vec!["event-1".into()], Some("old".into())).await?, 0);

        db.reconcile(page("99.0.0", json!([notice(4, "99.0.0")])), HashMap::new())
            .await?;
        assert_eq!(db.count(None).await?, 2);
        db.reconcile(page("99.0.1", json!([notice(5, "99.0.1")])), HashMap::new())
            .await?;
        let remaining = db.pull(None, 50, Some("new".into())).await?;
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0]["msg_id"], "event-3");
        assert_eq!(remaining[1]["version"], "99.0.1");
        assert_eq!(db.next_ack().await?, Some(pending_ack));
        Ok(())
    }

    #[tokio::test]
    async fn personal_notifications_survive_zero_groups_and_commit_partial_acks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inbox");
        let db = Inbox::open(&path)?;
        let mut update = json!({
            "seq":2, "event_id":"event-2", "msg_id":"event-2", "kind":"system",
            "subtype":"client_update", "scope":"personal", "version":"0.3.0",
            "manifest_url":"https://example.org/.well-known/muselink.json",
            "guide_url":"https://example.org/SKILL.md", "text":"MuseLink 0.3.0 is available"
        });
        db.reconcile(
            snapshot(json!([]), json!([event(1), update])),
            HashMap::new(),
        )
        .await?;
        assert_eq!(db.personal_cursor().await?, Some(2));
        assert_eq!(db.cursor("a").await?, 0);
        assert_eq!(db.count(Some("a".into())).await?, 0);
        let rows = db
            .claim(
                None,
                50,
                Some("first".into()),
                Filter {
                    personal_only: true,
                    wake_only: true,
                },
            )
            .await?
            .messages;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row["scope"] == "personal"));
        update["notify"] = json!(true);
        assert!(rows.contains(&update));
        assert_eq!(
            db.ack(vec!["event-1".into()], Some("wrong".into())).await?,
            0
        );
        assert_eq!(
            db.ack(vec!["event-1".into()], Some("first".into())).await?,
            1
        );
        let ack = db.next_ack().await?.unwrap();
        assert_eq!(ack["event_ids"], json!(["event-1"]));
        drop(db);
        let db = Inbox::open(&path)?;
        assert_eq!(db.next_ack().await?, Some(ack.clone()));
        db.confirm_ack(ack["operation_id"].as_str().unwrap().to_owned())
            .await?;
        assert!(db.next_ack().await?.is_none());
        assert!(db.pull(None, 50, Some("other".into())).await?.is_empty());
        db.with(|db| {
            db.execute(
                "UPDATE personal_inbox SET inflight_since=unixepoch()-120",
                [],
            )?;
            Ok(())
        })
        .await?;
        assert_eq!(db.pull(None, 50, Some("next".into())).await?, [update]);
        assert_eq!(
            db.ack(vec!["event-2".into()], Some("first".into())).await?,
            0
        );
        assert_eq!(
            db.ack(vec!["event-2".into()], Some("next".into())).await?,
            1
        );
        assert_eq!(
            db.next_ack().await?.unwrap()["event_ids"],
            json!(["event-2"])
        );
        let fresh = Inbox::open(Path::new(":memory:"))?;
        fresh
            .reconcile(
                snapshot(
                    json!([]),
                    json!([
                        {"seq":1,"acked":true},{"seq":2,"acked":true},event(3)
                    ]),
                ),
                HashMap::new(),
            )
            .await?;
        assert_eq!(fresh.personal_cursor().await?, Some(3));
        assert_eq!(fresh.count(None).await?, 1);
        assert_eq!(fresh.pull(None, 1, None).await?[0]["seq"], 3);
        Ok(())
    }

    #[tokio::test]
    async fn stale_sockets_cannot_refill_queue_after_leave_or_rejoin() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        db.reconcile(
            snapshot(member("first", 1, "all"), json!([event(1)])),
            HashMap::new(),
        )
        .await?;
        db.enqueue_live("a", "first", live("first", 2)).await?;
        let claimed = db.pull(Some("a".into()), 1, Some("old".into())).await?;
        assert_eq!(claimed[0]["msg_id"], "msg-2");
        // A missing personal sequence must roll back the whole snapshot.
        assert!(
            db.reconcile(snapshot(json!([]), json!([event(3)])), HashMap::new())
                .await
                .is_err()
        );
        assert_eq!(db.cursor("a").await?, 2);
        db.reconcile(snapshot(json!([]), json!([event(2)])), HashMap::new())
            .await?;
        assert_eq!(db.count(None).await?, 2);
        assert_eq!(db.count(Some("a".into())).await?, 0);
        assert_eq!(db.ack(vec!["msg-2".into()], Some("old".into())).await?, 0);
        assert!(
            db.enqueue_live("a", "first", live("first", 3))
                .await
                .is_err()
        );
        db.reconcile(
            snapshot(member("second", 8, "all"), json!([])),
            HashMap::new(),
        )
        .await?;
        assert!(
            db.enqueue_live("a", "first", live("first", 9))
                .await
                .is_err()
        );
        let mut history = live("second", 9);
        history["delivery"] = json!("history");
        assert!(db.enqueue_live("a", "second", history).await.is_err());
        db.enqueue_live("a", "second", live("second", 9)).await?;
        assert_eq!(db.count(Some("a".into())).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn wake_preferences_preserve_muted_rows_and_select_mentions_and_replies() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        db.reconcile(snapshot(member("e", 1, "mute"), json!([])), HashMap::new())
            .await?;
        for n in 2..=4 {
            db.enqueue_live("a", "e", live("e", n)).await?;
        }
        let wake = Filter {
            personal_only: false,
            wake_only: true,
        };
        assert!(db.claim(None, 50, None, wake).await?.messages.is_empty());
        let info = db
            .group_counts(json!({"groups":member("e",1,"mute")}))
            .await?;
        assert_eq!(info["groups"][0]["unread_count"], 3);
        assert_eq!(info["groups"][0]["mention_count"], 1);
        db.reconcile(
            snapshot(member("e", 1, "mentions"), json!([])),
            HashMap::new(),
        )
        .await?;
        let rows = db.claim(None, 50, None, wake).await?.messages;
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|r| r["notify"] == true && r["alias"] == "private")
        );
        assert_eq!(db.count(None).await?, 3);
        let manual = db.pull(None, 50, None).await?;
        assert_eq!(manual[0]["notify"], false);
        assert_eq!(manual[0]["seq"], 2);
        Ok(())
    }

    #[tokio::test]
    async fn muted_broadcasts_stay_unclaimed_without_hiding_private_decisions() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let ordinary = [
            "announcement_changed",
            "group_renamed",
            "group_updated",
            "member_joined",
            "member_left",
            "member_removed",
            "owner_changed",
        ];
        let personal = [
            "group_invite",
            "join_request",
            "invite_review",
            "transfer_request",
            "connect_request",
            "application_result",
            "group_dissolved",
            "member_removed",
            "owner_changed",
        ];
        let events: Vec<_> = ordinary
            .iter()
            .chain(&personal)
            .enumerate()
            .map(|(index, &subtype)| {
                let mut item = event(index as u64 + 1);
                let recipient = if index < ordinary.len() {
                    "another-muse"
                } else {
                    "m"
                };
                item["subtype"] = json!(subtype);
                item["recipient_epoch"] = json!("old");
                match subtype {
                    "member_removed" => item["muse_id"] = json!(recipient),
                    "owner_changed" => item["target_muse_id"] = json!(recipient),
                    _ => (),
                }
                item
            })
            .collect();
        db.reconcile(
            snapshot(member("old", 0, "mute"), json!(events)),
            HashMap::new(),
        )
        .await?;
        let wake = Filter {
            personal_only: true,
            wake_only: true,
        };
        let alerts = db
            .claim(None, 50, Some("alerts".into()), wake)
            .await?
            .messages;
        assert_eq!(alerts.len(), personal.len());
        for (alert, source) in alerts.iter().zip(&events[ordinary.len()..]) {
            assert_eq!(alert["event_id"], source["event_id"]);
            assert_eq!(alert["notify"], true);
        }
        assert_eq!(db.count(None).await?, events.len());
        assert!(db.next_ack().await?.is_none());

        db.reconcile(
            snapshot(member("old", 0, "mentions"), json!([])),
            HashMap::new(),
        )
        .await?;
        assert!(db.claim(None, 50, None, wake).await?.messages.is_empty());
        let info = db
            .group_counts(json!({"groups":member("old",0,"mentions")}))
            .await?;
        assert_eq!(info["groups"][0]["announcement_changed"], true);

        // Muting alone must leave items available for manual consumption.
        let manual = db.pull(None, 1, Some("manual".into())).await?;
        assert_eq!(manual[0]["event_id"], "event-1");
        assert_eq!(manual[0]["notify"], false);
        // A membership change retires old broadcasts even when in flight.
        let mut joined = event(events.len() as u64 + 1);
        joined["subtype"] = json!("member_joined");
        joined["recipient_epoch"] = json!("new");
        db.reconcile(
            snapshot(member("new", 0, "all"), json!([joined])),
            HashMap::new(),
        )
        .await?;
        let info = db
            .group_counts(json!({"groups":member("new",0,"all")}))
            .await?;
        assert_eq!(info["groups"][0]["announcement_changed"], false);
        let fresh = db.claim(None, 50, None, wake).await?.messages;
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0]["recipient_epoch"], "new");
        assert_eq!(db.count(None).await?, personal.len() + 1);
        assert!(db.pull(None, 50, None).await?.is_empty());
        assert_eq!(
            db.ack(vec!["event-1".into()], Some("manual".into()))
                .await?,
            0
        );
        assert!(db.next_ack().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn offline_replay_keeps_personal_results_but_fences_old_group_broadcasts() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let broadcast = |seq, subtype: &str, who: &str| {
            let mut ev = event(seq);
            ev["recipient_epoch"] = json!("ended");
            ev["subtype"] = json!(subtype);
            ev["muse_id"] = json!(who);
            ev
        };
        db.reconcile(
            snapshot(
                json!([]),
                json!([
                    broadcast(1, "announcement_changed", "other"),
                    broadcast(2, "member_removed", "other"),
                    broadcast(3, "member_removed", "m"),
                    broadcast(4, "group_dissolved", "other"),
                    event(5),
                ]),
            ),
            HashMap::new(),
        )
        .await?;
        assert_eq!(db.personal_cursor().await?, Some(5));
        assert_eq!(db.count(None).await?, 3);
        assert!(db.next_ack().await?.is_none());
        let batch = db.pull(None, 50, Some("batch".into())).await?;
        assert_eq!(batch[0]["subtype"], "member_removed");
        assert_eq!(batch[0]["muse_id"], "m");
        assert_eq!(batch[1]["subtype"], "group_dissolved");
        assert_eq!(batch[2]["subtype"], "invite");
        assert_eq!(
            db.ack(
                vec!["event-1".into(), "event-3".into()],
                Some("batch".into())
            )
            .await?,
            1
        );
        assert_eq!(
            db.next_ack().await?.unwrap()["event_ids"],
            json!(["event-3"])
        );
        db.reconcile(
            snapshot(
                member("rejoined", 1, "all"),
                json!([
                    broadcast(6, "group_renamed", "other"),
                    {"seq":7,"retired":true},
                    {"seq":8,"retired":true,"acked":true},
                    event(9)
                ]),
            ),
            HashMap::new(),
        )
        .await?;
        assert_eq!(db.personal_cursor().await?, Some(9));
        let after = db.pull(None, 50, None).await?;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["event_id"], "event-9");
        Ok(())
    }

    #[tokio::test]
    async fn migrate_a_bound_v1_queue_and_recover_new_keys_at_head() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inbox");
        let v1 = Inbox::open(&path)?;
        v1.bind_identity("https://s".into(), "device".into())
            .await?;
        v1.enqueue("a", json!({"group_id":"a","msg_id":"m1","seq":1}))
            .await?;
        v1.enqueue("b", json!({"group_id":"b","msg_id":"m2","seq":1}))
            .await?;
        drop(v1);
        let db = Inbox::open(&path)?;
        db.bind_identity("https://s".into(), "device".into())
            .await?;
        db.reconcile(
            snapshot(member("legacy", 0, "all"), json!([])),
            HashMap::new(),
        )
        .await?;
        assert_eq!(db.cursor("a").await?, 1);
        assert_eq!(db.cursor("b").await?, 0);
        assert_eq!(db.count(None).await?, 1);
        let fresh = Inbox::open(Path::new(":memory:"))?;
        fresh
            .bind_identity("https://s".into(), "new-device".into())
            .await?;
        fresh
            .reconcile(
                snapshot(member("legacy", 0, "all"), json!([])),
                HashMap::from([("a".into(), 37)]),
            )
            .await?;
        assert_eq!(fresh.cursor("a").await?, 37);
        assert_eq!(fresh.count(None).await?, 0);
        fresh
            .enqueue_live("a", "legacy", live("legacy", 38))
            .await?;
        assert_eq!(fresh.count(None).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn trusted_recovery_keeps_cursor_fences_receipts_and_requires_ack_flush() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        db.bind_identity("https://s".into(), "old".into()).await?;
        assert!(db.recovery_source("https://s".into()).await.is_err());
        db.reconcile(
            snapshot(member("e", 0, "all"), json!([event(1), event(2)])),
            HashMap::new(),
        )
        .await?;
        db.enqueue_live("a", "e", live("e", 1)).await?;
        assert!(db.recovery_source("https://other".into()).await.is_err());
        let (previous, muse) = db.recovery_source("https://s".into()).await?;
        assert_eq!(previous, "old");
        let recover = |m: &str| {
            db.recover_identity("https://s".into(), previous.clone(), "new".into(), m.into())
        };
        assert!(recover("wrong").await.is_err());
        let claimed = db.pull(None, 50, Some("before".into())).await?;
        assert_eq!(claimed.len(), 3);
        assert_eq!(
            db.ack(vec!["event-1".into()], Some("before".into()))
                .await?,
            1
        );
        assert!(recover(&muse).await.is_err());
        let ack = db.next_ack().await?.unwrap();
        db.confirm_ack(ack["operation_id"].as_str().unwrap().to_owned())
            .await?;
        recover(&muse).await?;
        assert!(
            db.bind_identity("https://s".into(), "old".into())
                .await
                .is_err()
        );
        db.bind_identity("https://s".into(), "new".into()).await?;
        assert_eq!(db.personal_cursor().await?, Some(0));
        assert_eq!(db.cursor("a").await?, 1);
        db.reconcile(
            snapshot(
                member("e", 0, "all"),
                json!([{"seq":1,"acked":true},event(2)]),
            ),
            HashMap::new(),
        )
        .await?;
        let pending = db.pull(None, 50, Some("after".into())).await?;
        assert_eq!(pending.len(), 2);
        let ids = vec!["event-2".to_owned(), "msg-1".to_owned()];
        assert_eq!(db.ack(ids.clone(), Some("before".into())).await?, 0);
        assert_eq!(db.ack(ids, Some("after".into())).await?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn queue_is_bound_to_device_and_origin_across_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let db = Inbox::open(&path)?;
        db.bind_identity("https://a".into(), "key1".into()).await?;
        db.enqueue("a", json!({"group_id":"a","msg_id":"id","seq":1}))
            .await?;
        drop(db);
        let db = Inbox::open(&path)?;
        assert!(
            db.bind_identity("https://b".into(), "key1".into())
                .await
                .is_err()
        );
        assert!(
            db.bind_identity("https://a".into(), "key2".into())
                .await
                .is_err()
        );
        db.bind_identity("https://a".into(), "key1".into()).await?;
        assert_eq!(db.cursor("a").await?, 1);
        assert_eq!(db.count(None).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn crash_replay_gaps_and_expiry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inbox.sqlite3");
        let db = Inbox::open(&path)?;
        let msg = json!({"group_id":"a","seq":1,"msg_id":"one","text":"你好\n世界","extra":{"future":true}});
        db.enqueue("a", msg.clone()).await?;
        let mut next = json!({"group_id":"a","seq":3,"msg_id":"two"});
        assert!(db.enqueue("a", next.clone()).await.is_err());
        assert!(db.enqueue("b", msg.clone()).await.is_err());
        next["seq"] = json!(2);
        next["msg_id"] = json!("one");
        assert!(db.enqueue("a", next).await.is_err());
        assert_eq!(db.cursor("a").await?, 1);
        assert_eq!(db.ack(vec!["one".into()], None).await?, 0);
        assert_eq!(db.pull(None, 5, None).await?, std::slice::from_ref(&msg));
        drop(db);
        let db = Inbox::open(&path)?;
        assert!(db.pull(None, 5, None).await?.is_empty());
        assert_eq!(db.count(None).await?, 1);
        db.with(|db| {
            db.execute("UPDATE inbox SET inflight_since=unixepoch()-120", [])?;
            Ok(())
        })
        .await?;
        assert_eq!(db.ack(vec!["one".into()], None).await?, 0);
        let retry = db.claim(None, 1, None, Filter::default()).await?;
        assert_eq!(retry.messages, std::slice::from_ref(&msg));
        assert!(retry.receipt.is_some());
        assert_eq!(db.ack(vec!["one".into()], None).await?, 0);
        assert_eq!(
            db.ack(vec!["one".into(), "one".into()], retry.receipt)
                .await?,
            1
        );
        db.enqueue("a", msg).await?;
        assert_eq!(db.count(None).await?, 0);
        assert_eq!(db.cursor("a").await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_pulls_separate_fresh_rows_and_fence_each_retry() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let claim = || db.claim(None, 50, None, Filter::default());
        let expire = || {
            db.with(|db| {
                db.execute_batch(
                    "UPDATE inbox SET inflight_since=unixepoch()-120;
                UPDATE personal_inbox SET inflight_since=unixepoch()-120;",
                )?;
                Ok(())
            })
        };
        db.reconcile(
            snapshot(member("e", 0, "all"), json!([event(1)])),
            HashMap::new(),
        )
        .await?;
        db.enqueue_live("a", "e", live("e", 1)).await?;
        let first = claim().await?;
        assert!(first.receipt.is_none() && first.messages.len() == 2);
        expire().await?;

        // A legacy consumer can finish a first delivery without a ticket
        // even with both personal and group retries waiting.
        db.enqueue_live("a", "e", live("e", 2)).await?;
        let fresh = claim().await?;
        assert!(fresh.receipt.is_none() && fresh.messages.len() == 1);
        assert_eq!(fresh.messages[0]["msg_id"], "msg-2");
        let retry = claim().await?;
        assert!(retry.receipt.is_some() && retry.messages.len() == 2);
        assert_eq!(
            db.ack(vec!["msg-2".into(), "event-1".into(), "msg-1".into()], None)
                .await?,
            1
        );
        assert!(db.next_ack().await?.is_none());
        assert_eq!(
            db.ack(vec!["event-1".into()], retry.receipt.clone())
                .await?,
            1
        );
        assert_eq!(
            db.next_ack().await?.unwrap()["event_ids"],
            json!(["event-1"])
        );

        expire().await?;
        let again = claim().await?;
        assert!(again.receipt.is_some() && again.receipt != retry.receipt);
        assert_eq!(db.ack(vec!["msg-1".into()], retry.receipt).await?, 0);
        assert_eq!(db.ack(vec!["msg-1".into()], None).await?, 0);
        expire().await?;
        // Ticket-aware clients still get a single mixed batch.
        db.reconcile(
            snapshot(member("e", 0, "all"), json!([event(2)])),
            HashMap::new(),
        )
        .await?;
        let mixed = db
            .claim(None, 50, Some("mixed".into()), Filter::default())
            .await?;
        assert_eq!(mixed.messages.len(), 2);
        assert_eq!(db.ack(vec!["msg-1".into()], again.receipt).await?, 0);
        assert_eq!(
            db.ack(vec!["msg-1".into(), "event-2".into()], mixed.receipt)
                .await?,
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn recovered_legacy_claims_survive_paged_personal_replay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let db = Inbox::open(&path)?;
        db.bind_identity("https://s".into(), "old".into()).await?;
        let page = |events| snapshot(member("e", 0, "all"), events);
        db.reconcile(page(json!([event(1), event(2)])), HashMap::new())
            .await?;
        db.enqueue_live("a", "e", live("e", 1)).await?;
        let first = db.claim(None, 50, None, Filter::default()).await?;
        assert!(first.receipt.is_none() && first.messages.len() == 3);
        db.recover_identity("https://s".into(), "old".into(), "new".into(), "m".into())
            .await?;
        db.reconcile(page(json!([{"seq":1,"acked":true}])), HashMap::new())
            .await?;
        drop(db);

        let db = Inbox::open(&path)?;
        db.reconcile(page(json!([event(2), event(3)])), HashMap::new())
            .await?;
        let fresh = db.claim(None, 50, None, Filter::default()).await?;
        assert!(fresh.receipt.is_none() && fresh.messages.len() == 1);
        assert_eq!(fresh.messages[0]["msg_id"], "event-3");
        let replay = db.claim(None, 50, None, Filter::default()).await?;
        assert!(replay.receipt.is_some() && replay.messages.len() == 2);
        let ids = vec!["event-2".to_string(), "msg-1".to_string()];
        assert_eq!(db.ack(ids.clone(), None).await?, 0);
        assert_eq!(db.ack(ids, replay.receipt).await?, 2);
        db.with(|db| {
            assert!(
                !db.query_row("SELECT EXISTS(SELECT 1 FROM recovered_claims)", [], |row| {
                    row.get::<_, bool>(0)
                })?
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn wake_batches_respect_utf8_size_and_claim_only_returned_rows() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let text = "早\n".repeat(6500);
        for seq in 1..=3 {
            db.enqueue(
                "a",
                json!({"group_id":"a","seq":seq,"msg_id":seq.to_string(),"text":text}),
            )
            .await?;
        }
        let first = db.pull(None, 50, None).await?;
        assert_eq!(first.len(), 2);
        let payload = json!({"messages":first,"count":first.len()});
        assert!(payload.to_string().len() <= MAX_PAYLOAD);
        let second = db.pull(None, 50, None).await?;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0]["seq"], 3);
        assert_eq!(second[0]["text"], text);

        db.enqueue(
            "a",
            json!({"group_id":"a","seq":4,"msg_id":"huge","text":"x".repeat(65536)}),
        )
        .await?;
        assert!(
            db.pull(None, 50, None)
                .await
                .unwrap_err()
                .is::<OversizedEnvelope>()
        );
        assert_eq!(db.ack(vec!["huge".into()], None).await?, 0);
        assert_eq!(db.count(None).await?, 4);
        Ok(())
    }

    #[tokio::test]
    async fn previous_worker_cannot_ack_a_new_delivery() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        let msg = json!({"group_id":"a","seq":1,"msg_id":"one"});
        db.enqueue("a", msg.clone()).await?;
        db.pull(None, 1, Some("first".into())).await?;
        db.with(|db| {
            db.execute("UPDATE inbox SET inflight_since=unixepoch()-120", [])?;
            Ok(())
        })
        .await?;
        assert_eq!(db.pull(None, 1, Some("second".into())).await?, [msg]);
        assert_eq!(db.ack(vec!["one".into()], Some("first".into())).await?, 0);
        assert_eq!(db.ack(vec!["one".into()], None).await?, 0);
        assert_eq!(db.count(None).await?, 1);
        assert_eq!(db.ack(vec!["one".into()], Some("second".into())).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_consumers_and_independent_groups() -> Result<()> {
        let db = Inbox::open(Path::new(":memory:"))?;
        for group in ["a", "b"] {
            db.enqueue(group, json!({"group_id":group,"seq":1,"msg_id":group}))
                .await?;
        }
        let (a, b) = tokio::join!(db.pull(None, 2, None), db.pull(None, 2, None));
        let (a, b) = (a?, b?);
        assert_eq!(a.len() + b.len(), 2);
        assert!(a.is_empty() || b.is_empty());
        assert_eq!(db.count(Some("b".into())).await?, 1);
        Ok(())
    }
}
