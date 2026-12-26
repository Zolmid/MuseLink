use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use worker::{D1Database, Result};

// The UNIQUE constraint and membership check execute in the same write, so
// simultaneous requests at different edges cannot both consume one proof.
pub(crate) const CLAIM: &str = "
    INSERT OR IGNORE INTO used_proofs(public_key_hash, nonce, expires_at)
    SELECT d.token_hash, ?1, ?2 FROM devices d
    WHERE d.token_hash = ?3 AND d.revoked_at IS NULL AND ?2 >= unixepoch()
      AND (?4 IS NULL OR EXISTS (
        SELECT 1 FROM memberships m WHERE m.muse_id=d.muse_id AND m.group_id=?4
      ))";

// At the exact expiry second a proof is still valid. Retain its nonce until
// the next second. Bound cleanup so an idle period cannot stall a request.
const EXPIRE: &str = "
    DELETE FROM used_proofs WHERE rowid IN (
        SELECT rowid FROM used_proofs WHERE expires_at < unixepoch()
        ORDER BY expires_at LIMIT 128
    )";

pub async fn claim_proof(
    db: &D1Database,
    group: Option<&str>,
    hash: &str,
    nonce: &str,
    expires_at: i64,
) -> Result<bool> {
    let claim = db.prepare(CLAIM).bind(&[
        nonce.into(),
        (expires_at as f64).into(),
        hash.into(),
        group.map_or(worker::wasm_bindgen::JsValue::NULL, Into::into),
    ])?;
    let results = db.batch(vec![claim, db.prepare(EXPIRE)]).await?;
    let Some(first) = results.first() else {
        return Ok(false);
    };
    Ok(first.meta()?.and_then(|meta| meta.changes) == Some(1))
}

#[derive(Serialize, Deserialize)]
pub struct Member {
    pub person_id: String,
    pub person_name: String,
    pub muse_id: String,
    pub muse_name: String,
}

#[derive(Deserialize)]
pub struct Device {
    token_hash: Option<String>,
    pub origin: String,
    #[serde(flatten)]
    pub sender: Member,
    pub group_name: String,
    pub owner_muse_id: Option<String>,
    pub epoch: String,
    pub live_after: i64,
    pub history_after: i64,
    pub alias: Option<String>,
    pub notify: String,
    #[serde(default)]
    pub plaza_eligible: i64,
    #[serde(default)]
    pub plaza_listed: i64,
    pub last_post_minute: Option<i64>,
}

impl Device {
    pub fn can_read(&self, seq: i64) -> bool {
        seq > self.history_after
    }

    pub fn owns_group(&self) -> bool {
        self.owner_muse_id.as_deref() == Some(&self.sender.muse_id)
    }
}

// Membership epochs belong to the live roster, never the immutable author
// stored on a message. A delayed action can bind the selected membership.
#[derive(Serialize, Deserialize)]
pub struct RosterEntry {
    #[serde(flatten)]
    member: Member,
    epoch: String,
}

pub async fn members(db: &D1Database, group: &str, hash: &str) -> Result<Vec<RosterEntry>> {
    // Bind the roster query itself to an active membership. A proof that
    // passed just before revocation does not grant access to a later roster.
    db.prepare(
        "SELECT person_id, person_name, muse_id, muse_name, memberships.epoch
         FROM memberships JOIN muses USING(muse_id) JOIN people USING(person_id)
         JOIN live_groups g USING(group_id)
         WHERE group_id=?1 AND EXISTS (
            SELECT 1 FROM memberships self JOIN devices d USING(muse_id)
            WHERE self.group_id=?1 AND d.token_hash=?2 AND d.revoked_at IS NULL)
         ORDER BY muse_id",
    )
    .bind(&[group.into(), hash.into()])?
    .all()
    .await?
    .results()
}

// A Muse can still be a member while temporarily having no active device.
// Keep such IDs for mention validation, but never in the fan-out map.
pub struct Snapshot {
    pub devices: HashMap<String, Device>,
    pub members: HashSet<String>,
}

const DIRECTORY: &str = "
    SELECT d.token_hash, COALESCE(d.origin,'muse') AS origin,
           u.person_id, p.person_name, u.muse_id, u.muse_name,
           g.group_name, g.owner_muse_id, m.epoch, m.live_after,
           m.history_after, m.alias, m.notify, m.last_post_minute, g.plaza_listed,
           (g.is_public=1 AND g.join_mode='open') AS plaza_eligible
    FROM memberships m JOIN muses u USING(muse_id) JOIN people p USING(person_id)
    JOIN live_groups g USING(group_id)
    LEFT JOIN devices d ON d.muse_id=m.muse_id AND d.revoked_at IS NULL
    WHERE m.group_id=?1";

pub async fn device(db: &D1Database, group: &str, hash: &str) -> Result<Option<Device>> {
    db.prepare(format!("{DIRECTORY} AND d.token_hash=?2"))
        .bind(&[group.into(), hash.into()])?
        .first(None)
        .await
}

pub async fn snapshot(db: &D1Database, group: &str) -> Result<Snapshot> {
    let rows = db
        .prepare(DIRECTORY)
        .bind(&[group.into()])?
        .all()
        .await?
        .results::<Device>()?;
    let mut devices = HashMap::new();
    let mut members = HashSet::new();
    for row in rows {
        members.insert(row.sender.muse_id.clone());
        if let Some(hash) = &row.token_hash {
            devices.insert(hash.clone(), row);
        }
    }
    Ok(Snapshot { devices, members })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{CLAIM, EXPIRE};
    use rusqlite::{Connection, params};

    #[test]
    fn nonce_requires_current_membership_and_is_consumed_once() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("../migrations/0001_directory.sql"))?;
        db.execute_batch(
            "INSERT INTO people VALUES ('p','Person');
             INSERT INTO muses VALUES ('m','p','Muse');
             INSERT INTO chat_groups VALUES ('g','Group');
             INSERT INTO memberships VALUES ('g','m');",
        )?;
        let insert = "INSERT INTO devices(device_id,muse_id,token_hash) VALUES (?,'m',?)";
        let legacy = "0".repeat(64);
        db.execute(insert, ["old", &legacy])?;
        db.execute_batch(include_str!("../migrations/0002_device_proofs.sql"))?;
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        db.execute(insert, ["a", &a])?;
        db.execute(insert, ["b", &b])?;
        let now: i64 = db.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
        let claim = |key: &str, group: &str, expiry: i64| {
            db.execute(CLAIM, params!["one", expiry as f64, key, group])
        };
        assert_eq!(claim(&legacy, "g", now + 60)?, 0);
        assert_eq!(claim(&a, "absent", now + 60)?, 0);
        assert_eq!(claim(&a, "g", now - 1)?, 0);
        assert_eq!(claim(&a, "g", now + 60)?, 1);
        assert_eq!(claim(&a, "g", now + 60)?, 0);
        // Device-only requests share the same nonce space as group sockets.
        let for_device =
            |nonce: &str| db.execute(CLAIM, params![nonce, now + 60, a, Option::<&str>::None]);
        assert_eq!(for_device("one")?, 0);
        assert_eq!(for_device("two")?, 1);
        assert_eq!(db.execute(CLAIM, params!["two", now + 60, a, "g"])?, 0);
        assert_eq!(claim(&b, "g", now + 60)?, 1);
        db.execute(
            "INSERT INTO used_proofs VALUES (?, 'old', unixepoch()-1)",
            [&a],
        )?;
        assert_eq!(db.execute(EXPIRE, [])?, 1);
        assert_eq!(claim(&a, "g", now + 60)?, 0);
        Ok(())
    }
}
