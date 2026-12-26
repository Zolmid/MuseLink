//! Offline D1/Room export simulation. These tests never access Wrangler, the
//! network, user queues or service credentials.
#![cfg(not(target_arch = "wasm32"))]

use rusqlite::{Connection, Result, params};
use std::{fs, path::PathBuf};
use uuid::Uuid;

const MIGRATIONS: [(&str, &str); 10] = [
    (
        "0001_directory.sql",
        include_str!("../migrations/0001_directory.sql"),
    ),
    (
        "0002_device_proofs.sql",
        include_str!("../migrations/0002_device_proofs.sql"),
    ),
    (
        "0003_admin_forms.sql",
        include_str!("../migrations/0003_admin_forms.sql"),
    ),
    (
        "0004_self_service.sql",
        include_str!("../migrations/0004_self_service.sql"),
    ),
    (
        "0005_admission.sql",
        include_str!("../migrations/0005_admission.sql"),
    ),
    (
        "0006_connection_reports.sql",
        include_str!("../migrations/0006_connection_reports.sql"),
    ),
    (
        "0007_public_enrollment.sql",
        include_str!("../migrations/0007_public_enrollment.sql"),
    ),
    (
        "0008_connection_method.sql",
        include_str!("../migrations/0008_connection_method.sql"),
    ),
    (
        "0009_group_admission.sql",
        include_str!("../migrations/0009_group_admission.sql"),
    ),
    (
        "0010_group_numbers.sql",
        include_str!("../migrations/0010_group_numbers.sql"),
    ),
];
const OWNER: &str = include_str!("../rollback/confirm-legacy-owner.sql");
const CHECK_ROOM: &str = include_str!("../rollback/verify-room.sql");
const RESTORE: &str = include_str!("../rollback/0008-0004_to_0003.sql");

fn apply(db: &Connection, from: usize, to: usize) -> Result<()> {
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
        CREATE TABLE IF NOT EXISTS d1_migrations(
            id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE,
            applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL
        )",
    )?;
    for (name, sql) in &MIGRATIONS[from..to] {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        tx.execute("INSERT INTO d1_migrations(name) VALUES(?)", [name])?;
        tx.commit()?;
    }
    Ok(())
}

fn legacy(db: &Connection) -> Result<()> {
    apply(db, 0, 3)?;
    db.execute_batch("
        INSERT INTO people VALUES('p','Shared owner');
        INSERT INTO muses VALUES('ma','p','Same name'),('mb','p','Same name'),('mc','p','Same name');
        INSERT INTO chat_groups VALUES('g','Fixture');
        INSERT INTO memberships VALUES('g','ma'),('g','mb');
        INSERT INTO admin_forms VALUES('consumable',123456);
    ")?;
    let active = "a".repeat(64);
    db.execute(
        "INSERT INTO devices(device_id,muse_id,token_hash) VALUES('da','ma',?1),('db','mb',?2)",
        params![active, "b".repeat(64)],
    )?;
    db.execute(
        "INSERT INTO used_proofs VALUES(?1,'consumed',123456)",
        [active],
    )?;
    Ok(())
}

fn scalar(db: &Connection, sql: &str) -> Result<i64> {
    db.query_row(sql, [], |r| r.get(0))
}

#[test]
fn migration_preserves_legacy_users_and_never_guesses_an_owner() -> Result<()> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, MIGRATIONS.len())?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM chat_groups WHERE group_id='g' AND creator_muse_id IS NULL
         AND owner_muse_id IS NULL AND is_public=0 AND join_mode='approval' AND history_mode='since'"
        )?,
        1
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM memberships WHERE group_id='g' AND epoch='legacy'
         AND history_after=0 AND live_after=0"
        )?,
        2
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM memberships m JOIN chat_groups g USING(group_id)
         WHERE m.muse_id=g.owner_muse_id"
        )?,
        0
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM devices WHERE revoked_at IS NULL")?,
        2
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM used_proofs WHERE nonce='consumed'"
        )?,
        1
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
        0
    );
    Ok(())
}

#[test]
fn verified_owner_is_distinct_from_creator_and_sibling_muses() -> Result<()> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, MIGRATIONS.len())?;
    let assign = |target: &str, version: i64, creator: Option<&str>| {
        db.execute(OWNER, params!["g", target, version, creator])
    };
    assert_eq!(assign("mc", 1, None)?, 0); // same person, no membership
    assert_eq!(assign("ma", 2, None)?, 0); // stale operator worksheet
    assert_eq!(assign("ma", 1, Some("unknown"))?, 0);
    assert_eq!(assign("ma", 1, Some("mb"))?, 1);
    assert_eq!(assign("mb", 2, Some("mb"))?, 0); // no re-assignment by migration
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM chat_groups WHERE group_id='g' AND
         owner_muse_id='ma' AND creator_muse_id='mb' AND version=2"
        )?,
        1
    );
    db.execute(
        "UPDATE memberships SET alias='private' WHERE group_id='g' AND muse_id='mb'",
        [],
    )?;
    let query="SELECT (g.owner_muse_id=m.muse_id),m.alias FROM memberships m JOIN chat_groups g USING(group_id)
               WHERE m.muse_id=? AND m.group_id='g'";
    let self_view = |id: &str| {
        db.query_row(query, [id], |r| {
            Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?))
        })
    };
    assert_eq!(self_view("ma")?, (true, String::new()));
    assert_eq!(self_view("mb")?, (false, "private".into()));
    assert!(matches!(
        self_view("mc"),
        Err(rusqlite::Error::QueryReturnedNoRows)
    ));
    Ok(())
}

// The only filesystem writes are synthetic exports inside this test-owned
// temporary directory. Inputs are re-attached explicitly read-only.
struct Exports(PathBuf);
impl Drop for Exports {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Exports {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("muselink-migration-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let f = Self(root);
        {
            let db = f.open("before")?;
            legacy(&db)?;
        }
        fs::copy(f.0.join("before"), f.0.join("current")).unwrap();
        // The archived 0008 -> 0003 rollback only accepts its exact source schema.
        apply(&f.open("current")?, 3, 8)?;
        f.open("room_before")?.execute_batch(r#"
            CREATE TABLE messages(seq INTEGER PRIMARY KEY, muse_id TEXT NOT NULL, origin TEXT NOT NULL,
               client_msg_id TEXT NOT NULL, payload_hash TEXT NOT NULL, msg_id TEXT NOT NULL UNIQUE,
               envelope TEXT NOT NULL, UNIQUE(muse_id,origin,client_msg_id)) STRICT;
            INSERT INTO messages VALUES(1,'ma','muse','send-1','fixture-hash','msg-1',
                '{"seq":1,"msg_id":"msg-1","group_id":"g","sender":{"muse_id":"ma"},"text":"fixture"}');
        "#)?;
        fs::copy(f.0.join("room_before"), f.0.join("room_current")).unwrap();
        f.open("room_current")?.execute_batch("CREATE TABLE room_meta(
            singleton INTEGER PRIMARY KEY,legacy_name TEXT NOT NULL,last_all INTEGER NOT NULL DEFAULT 0);
            INSERT INTO room_meta VALUES(1,'Fixture',0);")?;
        Ok(f)
    }
    fn open(&self, name: &str) -> Result<Connection> {
        Connection::open(self.0.join(name))
    }
    fn output(&self) -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        apply(&db, 0, 3)?;
        for (name, schema) in [
            ("before", "v1"),
            ("current", "v2"),
            ("room_before", "old_room"),
            ("room_current", "current_room"),
        ] {
            let uri = format!("file:{}?mode=ro", self.0.join(name).display());
            db.execute(&format!("ATTACH DATABASE ? AS {schema}"), [uri])?;
        }
        db.execute_batch(
            "CREATE TEMP TABLE selected_room(group_id TEXT NOT NULL);
                          INSERT INTO selected_room VALUES('g')",
        )?;
        Ok(db)
    }
}

#[test]
fn no_change_rebuilds_an_isolated_v1_copy_and_allows_reupgrade() -> Result<()> {
    let input = Exports::new()?;
    let out = input.output()?;
    out.execute_batch(CHECK_ROOM)?;
    out.execute_batch(RESTORE)?;
    assert_eq!(scalar(&out, "SELECT count(*) FROM main.d1_migrations")?, 3);
    assert_eq!(scalar(&out, "SELECT count(*) FROM v2.d1_migrations")?, 8);
    for table in [
        "people",
        "muses",
        "chat_groups",
        "memberships",
        "devices",
        "used_proofs",
        "admin_forms",
    ] {
        for (src, dst) in [("main", "v1"), ("v1", "main")] {
            let difference = format!(
                "SELECT count(*) FROM (SELECT * FROM {src}.{table} EXCEPT SELECT * FROM {dst}.{table})"
            );
            assert_eq!(scalar(&out, &difference)?, 0, "{src}.{table}");
        }
    }
    assert_eq!(scalar(&out, "SELECT count(*) FROM main.memberships")?, 2);
    assert_eq!(
        scalar(
            &out,
            "SELECT count(*) FROM current_room.messages WHERE msg_id='msg-1' AND client_msg_id='send-1'"
        )?,
        1
    );
    assert!(
        out.execute("UPDATE v1.people SET person_name='blocked'", [])
            .is_err()
    );
    assert!(
        out.execute("UPDATE v2.people SET person_name='blocked'", [])
            .is_err()
    );
    apply(&out, 3, MIGRATIONS.len())?;
    assert_eq!(
        scalar(
            &out,
            "SELECT count(*) FROM main.chat_groups WHERE owner_muse_id IS NULL"
        )?,
        1
    );
    Ok(())
}

fn refused(db: &Connection) -> Result<()> {
    let result = db.execute_batch(RESTORE);
    assert!(
        matches!(result,Err(rusqlite::Error::SqliteFailure(ref code,_))
        if code.extended_code==rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
        "expected the explicit downgrade guard, got {result:?}"
    );
    assert!(db.is_autocommit());
    assert_eq!(scalar(db, "SELECT count(*) FROM main.people")?, 0);
    assert_eq!(scalar(db, "SELECT count(*) FROM main.memberships")?, 0);
    assert_eq!(scalar(db, "SELECT count(*) FROM main.devices")?, 0);
    Ok(())
}

#[test]
fn downgrade_rejects_new_groups_grants_receipts_and_revocation_changes() -> Result<()> {
    for sql in [
        "INSERT INTO chat_groups(group_id,group_name) VALUES('new','Fixture')",
        "UPDATE chat_groups SET owner_muse_id='ma',creator_muse_id='ma'",
        "UPDATE chat_groups SET dissolved_at=unixepoch()",
        "UPDATE chat_groups SET history_mode='all'",
        "UPDATE memberships SET epoch='rejoined' WHERE muse_id='ma'",
        "UPDATE memberships SET history_after=4,live_after=5 WHERE muse_id='ma'",
        "UPDATE memberships SET alias='new' WHERE muse_id='mb'",
        "DELETE FROM memberships WHERE muse_id='mb'",
        "INSERT INTO memberships(group_id,muse_id) VALUES('g','mc')",
        "UPDATE devices SET revoked_at=unixepoch() WHERE device_id='da'",
        "DELETE FROM used_proofs",
        "INSERT INTO personal(recipient,seq,event_id,subtype,detail) VALUES('mc',1,'e','invite','{}')",
        "INSERT INTO operations(muse_id,operation_id,fingerprint,response) VALUES('mc','o','mock','{}')",
        "INSERT INTO invite_blocks VALUES('ma','mb')",
        "INSERT INTO bans VALUES('g','mc')",
        "INSERT INTO enrollment_proofs VALUES('hash','nonce',1)",
        "INSERT INTO enrollment_quota VALUES('bucket',1,1)",
        "INSERT INTO enrollments VALUES(printf('%064d',1),printf('%032d',2),printf('%032d',3),'person','muse',1)",
        "INSERT INTO d1_migrations(name) VALUES('0008_unknown.sql')",
    ] {
        let input = Exports::new()?;
        input.open("current")?.execute_batch(sql)?;
        let out = input.output()?;
        out.execute_batch(CHECK_ROOM)?;
        refused(&out)?;
        assert_ne!(scalar(&out, "SELECT count(*) FROM v2.memberships")?, 0);
    }
    Ok(())
}

#[test]
fn downgrade_cannot_ignore_missing_changed_or_misidentified_rooms() -> Result<()> {
    let input = Exports::new()?;
    let out = input.output()?;
    refused(&out)?; // D1 is pristine, but no room was checked.
    let out = input.output()?;
    out.execute("UPDATE temp.selected_room SET group_id='other'", [])?;
    assert!(out.execute_batch(CHECK_ROOM).is_err());
    refused(&out)?;
    for sql in [
        "UPDATE messages SET payload_hash='other'",
        "INSERT INTO messages VALUES(2,'mb','muse','send-2','hash','msg-2','{}')",
    ] {
        let fresh = Exports::new()?;
        fresh.open("room_current")?.execute_batch(sql)?;
        let out = fresh.output()?;
        assert!(out.execute_batch(CHECK_ROOM).is_err());
        refused(&out)?;
    }
    Ok(())
}

#[test]
fn old_official_reports_keep_private_ids_without_guessing() -> Result<()> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, 5)?;
    db.execute_batch("INSERT INTO connections(request_id,group_id,initiator,target_muse_id,status,a_official_id,c_official_id,expires_at)
        VALUES('one','g','ma','mb','official','id-a',NULL,200),
              ('two','g','ma','mc','verified','own-a','own-c',300),
              ('new','g','mb','mc','pending',NULL,NULL,400);")?;
    apply(&db, 5, MIGRATIONS.len())?;
    for (id, own, peer) in [
        ("one", "connected", "unknown"),
        ("two", "connected", "connected"),
        ("new", "unreported", "unreported"),
    ] {
        let n: i64 = db.query_row(
            "SELECT count(*) FROM connections WHERE request_id=? AND a_state=? AND c_state=? AND method='link'",
            [id, own, peer],
            |row| row.get(0),
        )?;
        assert_eq!(n, 1);
    }
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM connections WHERE status='verified' AND a_official_id='own-a' AND c_official_id='own-c'"
        )?,
        1
    );
    Ok(())
}

#[test]
fn activation_quota_and_one_use_proposal_are_transactional() -> Result<()> {
    let db = Connection::open_in_memory()?;
    apply(&db, 0, MIGRATIONS.len())?;
    db.execute_batch("INSERT INTO enrollment_quota VALUES('hour',10,3600);
      INSERT INTO enrollments VALUES(printf('%064d',1),printf('%032d',2),printf('%032d',3),'person','muse',900)")?;
    {
        let tx = db.unchecked_transaction()?;
        tx.execute("DELETE FROM enrollments", [])?;
        assert!(
            tx.execute(
                "UPDATE enrollment_quota SET accepted=accepted+1 WHERE bucket='hour'",
                []
            )
            .is_err()
        );
    }
    assert_eq!(scalar(&db, "SELECT count(*) FROM enrollments")?, 1);
    assert_eq!(scalar(&db, "SELECT accepted FROM enrollment_quota")?, 10);
    Ok(())
}

#[test]
fn named_handoffs_do_not_infer_a_method_from_link_retention() -> Result<()> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, 7)?;
    db.execute_batch(
        "INSERT INTO connections(request_id,group_id,initiator,target_muse_id,status,expires_at)
      VALUES('old','g','ma','mb','verified',100)",
    )?;
    apply(&db, 7, 8)?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM connections WHERE method='link' AND link IS NULL"
        )?,
        1
    );
    db.execute_batch(
        "INSERT INTO connections(request_id,group_id,initiator,target_muse_id,method,expires_at)
      VALUES('new','g','mb','mc','name',100)",
    )?;
    assert!(
        db.execute(
            "UPDATE connections SET link='invalid' WHERE request_id='new'",
            []
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE connections SET method='unknown' WHERE request_id='new'",
            []
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn permanent_numbers_survive_dissolution_and_legacy_backfill() -> Result<()> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, 8)?;
    db.execute_batch("INSERT INTO chat_groups(group_id,group_name,is_public,join_mode,dissolved_at)
      VALUES('old','Archived',0,'approval',1),('public','Hiking',1,'open',NULL),('legacy','Test',1,'invite',NULL);")?;
    apply(&db, 8, MIGRATIONS.len())?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM chat_groups WHERE join_mode='approval'"
        )?,
        3
    );
    assert_eq!(
        scalar(&db, "SELECT count(DISTINCT group_number) FROM chat_groups")?,
        4
    );
    let original = scalar(
        &db,
        "SELECT CAST(group_number AS INTEGER) FROM chat_groups WHERE group_id='g'",
    )?;
    db.execute_batch("UPDATE chat_groups SET group_name='Renamed',is_public=1,join_mode='open',owner_muse_id='mb' WHERE group_id='g';
        UPDATE chat_groups SET is_public=0,dissolved_at=unixepoch() WHERE group_id='g';
        INSERT INTO chat_groups(group_id,group_name) VALUES('new','Renamed'),('another','Renamed');")?;
    assert_eq!(
        scalar(
            &db,
            "SELECT CAST(group_number AS INTEGER) FROM chat_groups WHERE group_id='g'"
        )?,
        original
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM chat_groups WHERE length(group_number)=12 AND group_number NOT GLOB '*[^0-9]*' AND substr(group_number,1,1)<>'0'"
        )?,
        6
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM chat_groups WHERE join_mode='invite'"
        )?,
        0
    );
    assert!(
        db.execute("DELETE FROM chat_groups WHERE group_id='g'", [])
            .is_err()
    );
    assert!(
        db.execute(
            "UPDATE chat_groups SET group_number='841632951754' WHERE group_id='g'",
            []
        )
        .is_err()
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
        0
    );
    Ok(())
}
