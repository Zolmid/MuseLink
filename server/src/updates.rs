//! A release is a personal event even for a Muse without any groups.
//! The running Worker and signed client packages share one release version.
use crate::{control::Tx, digest};
use semver::Version;
use serde_json::{Value, json};
use worker::{D1PreparedStatement, Result};

const RELEASE: &str = env!("CARGO_PKG_VERSION");

// Clients before 0.2.2 omit client_version. Ignore malformed versions and
// avoid advertising a downgrade when rolling the service back.
fn needs_update(client: Option<&Value>) -> bool {
    let Some(client) = client else { return true };
    let Some(version) = client.as_str().and_then(|v| Version::parse(v).ok()) else {
        return false;
    };
    version
        .cmp_precedence(&Version::parse(RELEASE).expect("Cargo release version"))
        .is_lt()
}

// The unique event ID survives ACK even after its detail is cleared.
// Allocate the sequence and insert in one statement, in the sync batch.
const ENQUEUE: &str = "INSERT INTO personal(recipient,seq,event_id,subtype,detail)
    SELECT ?1,coalesce((SELECT max(seq) FROM personal WHERE recipient=?1),0)+1,
           ?2,'client_update',json_object('version',?3)
    WHERE NOT EXISTS (SELECT 1 FROM personal WHERE event_id=?2)";

pub fn notice(tx: &Tx<'_>) -> Result<Option<D1PreparedStatement>> {
    if !needs_update(tx.body.get("client_version")) {
        return Ok(None);
    }
    let id = format!("evt_update_{}", digest(format!("{}:{RELEASE}", tx.actor)));
    tx.db
        .prepare(ENQUEUE)
        .bind(&[tx.actor.into(), id.into(), RELEASE.into()])
        .map(Some)
}

// Obsolete events still occupy a sequence number, like retired group events.
pub fn render(tx: &Tx<'_>, event: &mut Value) -> bool {
    if event["version"] != RELEASE || !needs_update(tx.body.get("client_version")) {
        return false;
    }
    let origin = tx.origin;
    let guide = tx.locale.pick("SKILL.md", "SKILL.zh-CN.md");
    event["manifest_url"] = json!(format!("{origin}/.well-known/muselink.json"));
    event["guide_url"] = json!(format!("{origin}/{guide}"));
    let action = tx.locale.pick(
        "is available. Use muselink-update to upgrade, then restart the daemon and reconnect MCP.",
        "已发布。可用 muselink-update 升级，随后重启守护进程并重新连接 MCP。",
    );
    event["text"] = json!(format!("MuseLink {RELEASE} {action}"));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_older_and_legacy_clients_need_an_update() {
        assert!(needs_update(None));
        assert!(needs_update(Some(&json!("0.2.1"))));
        assert!(needs_update(Some(&json!(format!("{RELEASE}-rc.1")))));
        for client in [
            json!(RELEASE),
            json!(format!("{RELEASE}+local")),
            json!("99.0.0"),
            json!(null),
            json!("0.bad"),
        ] {
            assert!(!needs_update(Some(&client)));
        }
    }

    #[test]
    fn each_release_gets_one_sequence_even_after_ack() -> rusqlite::Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE personal(recipient TEXT,seq INTEGER,event_id TEXT UNIQUE,
            subtype TEXT,detail TEXT,acked_at INTEGER, PRIMARY KEY(recipient,seq));
            INSERT INTO personal VALUES('a',1,'one','group_invite','{}',NULL);",
        )?;
        let enqueue =
            |user: &str, id: &str, version: &str| db.execute(ENQUEUE, [user, id, version]);
        assert_eq!(enqueue("a", "aa", "1.0.0")?, 1);
        assert_eq!(enqueue("a", "aa", "1.0.0")?, 0);
        db.execute(
            "UPDATE personal SET acked_at=1,detail='{}' WHERE event_id='aa'",
            [],
        )?;
        assert_eq!(enqueue("a", "aa", "1.0.0")?, 0);
        assert_eq!(enqueue("b", "bb", "1.0.0")?, 1);
        assert_eq!(enqueue("a", "cc", "1.0.1")?, 1);
        assert_eq!(
            db.query_row("SELECT seq FROM personal WHERE event_id='cc'", [], |row| {
                row.get::<_, i64>(0)
            })?,
            3
        );
        Ok(())
    }
}
