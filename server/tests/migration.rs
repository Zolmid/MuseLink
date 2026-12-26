//! Offline D1/Room export simulation. These tests never access Wrangler, the
//! network, user queues or service credentials.
#![cfg(not(target_arch = "wasm32"))]

#[path = "../src/files/cleanup.rs"]
mod cleanup;
#[path = "../src/small_groups/sql.rs"]
mod small_groups;

use rusqlite::{Connection, Result, params};
use std::{fs, path::PathBuf};
use uuid::Uuid;

const MIGRATIONS: [(&str, &str); 16] = [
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
    (
        "0011_files.sql",
        include_str!("../migrations/0011_files.sql"),
    ),
    (
        "0012_small_groups.sql",
        include_str!("../migrations/0012_small_groups.sql"),
    ),
    (
        "0013_group_plaza.sql",
        include_str!("../migrations/0013_group_plaza.sql"),
    ),
    (
        "0014_join_questions.sql",
        include_str!("../migrations/0014_join_questions.sql"),
    ),
    (
        "0015_directory_sync.sql",
        include_str!("../migrations/0015_directory_sync.sql"),
    ),
    (
        "0016_official_group.sql",
        include_str!("../migrations/0016_official_group.sql"),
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

const CHECK_0010: &str = include_str!("../rollback/verify-0010.sql");

fn frozen_upgrade() -> Result<Exports> {
    let input = Exports::new()?;
    // "current" in the archived rollback fixture is already at 0008.
    input.open("current")?.execute_batch(
        "UPDATE chat_groups SET creator_muse_id='ma',owner_muse_id='mb',version=5;
         UPDATE memberships SET epoch='rejoined',alias='private',live_after=1,history_after=1
           WHERE muse_id='ma';
         INSERT INTO chat_groups(group_id,group_name,owner_muse_id,is_public,join_mode)
           VALUES('one','Same','mb',0,'open'),('two','Same','mb',1,'open'),('three','Same','mb',0,'open');
         INSERT INTO memberships(group_id,muse_id) VALUES('one','mb'),('two','mb'),('three','mb');
         INSERT INTO invitations(invite_id,group_id,inviter_id,inviter_epoch,status,expires_at)
           SELECT group_id,group_id,'mb','legacy','active',unixepoch()+3600 FROM chat_groups;
         INSERT INTO join_applications(application_id,group_id,applicant_id,invite_id,reason,status,expires_at)
           SELECT group_id,group_id,'mc',group_id,'','pending',CASE WHEN group_id='three'
             THEN 1 ELSE unixepoch()+3600 END FROM chat_groups;
         INSERT INTO personal(recipient,seq,event_id,subtype,detail,acked_at)
           VALUES('mc',1,'evt_existing','group_invite','{}',1);
         INSERT INTO operations(muse_id,operation_id,fingerprint,response) VALUES('mb','op','hash','{}');",
    )?;
    fs::copy(input.0.join("current"), input.0.join("upgraded")).unwrap();
    apply(&input.open("upgraded")?, 8, 10)?;
    Ok(input)
}

fn compare_0010(input: &Exports) -> Result<Vec<String>> {
    let db = Connection::open_in_memory()?;
    for (file, alias) in [("current", "v8"), ("upgraded", "v10")] {
        let uri = format!("file:{}?mode=ro", input.0.join(file).display());
        db.execute(&format!("ATTACH DATABASE ? AS {alias}"), [uri])?;
    }
    db.execute_batch("PRAGMA query_only=ON")?;
    db.prepare(CHECK_0010)?
        .query_map([], |row| row.get(0))?
        .collect()
}

#[test]
fn frozen_0008_to_0010_preserves_grants_and_can_restore_before_publication() -> Result<()> {
    let input = frozen_upgrade()?;
    assert!(compare_0010(&input)?.is_empty());
    let db = input.open("upgraded")?;
    assert_eq!(scalar(&db, "SELECT count(*) FROM personal")?, 3);
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM personal WHERE recipient='mc' AND acked_at IS NULL
         AND subtype='application_result' AND json_extract(detail,'$.status')='invalid'
         AND json_extract(detail,'$.version')=2 AND json_extract(detail,'$.application_id')=group_id
         AND ((seq=2 AND group_id='one') OR (seq=3 AND group_id='two'))"
        )?,
        2
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM join_applications WHERE status='pending' AND group_id='g'"
        )?,
        1
    );
    assert_eq!(scalar(&db, "SELECT count(*) FROM live_invitations")?, 4);
    drop(db);
    // Restore a frozen snapshot in isolation. Regenerating numbers is only
    // appropriate here because no migrated identifier has ever been served.
    fs::copy(input.0.join("current"), input.0.join("restored")).unwrap();
    let restored = input.open("restored")?;
    assert_eq!(scalar(&restored, "SELECT count(*) FROM d1_migrations")?, 8);
    assert_eq!(scalar(&restored, "SELECT count(*) FROM personal")?, 1);
    assert_eq!(
        scalar(
            &restored,
            "SELECT count(*) FROM join_applications WHERE status='pending'"
        )?,
        4
    );
    assert_eq!(
        scalar(
            &restored,
            "SELECT count(*) FROM chat_groups WHERE group_id='g'
       AND owner_muse_id='mb' AND creator_muse_id='ma' AND version=5 AND join_mode='invite'"
        )?,
        1
    );
    apply(&restored, 8, 10)?;
    drop(restored);
    fs::copy(input.0.join("restored"), input.0.join("upgraded")).unwrap();
    assert!(compare_0010(&input)?.is_empty());
    Ok(())
}

#[test]
fn frozen_0008_to_0010_detects_changes_during_cutover() -> Result<()> {
    let input = frozen_upgrade()?;
    input.open("upgraded")?.execute_batch(
        "UPDATE devices SET revoked_at=1 WHERE device_id='da';
         DELETE FROM used_proofs;
         UPDATE memberships SET history_after=0;
         UPDATE chat_groups SET owner_muse_id='ma' WHERE group_id='g';
         UPDATE join_applications SET version=77 WHERE group_id='one';
         DELETE FROM operations;
         DELETE FROM personal WHERE seq=1;",
    )?;
    assert_eq!(
        compare_0010(&input)?,
        [
            "groups",
            "memberships",
            "applications",
            "invitations",
            "devices",
            "used_proofs",
            "operations",
            "prior_events"
        ]
    );
    Ok(())
}

#[test]
fn files_0011_preserves_directory_and_frozen_restore_point() -> Result<()> {
    let input = frozen_upgrade()?;
    let before = input.open("upgraded")?;
    let number = scalar(
        &before,
        "SELECT CAST(group_number AS INTEGER) FROM chat_groups WHERE group_id='g'",
    )?;
    drop(before);
    fs::copy(input.0.join("upgraded"), input.0.join("files")).unwrap();
    let db = input.open("files")?;
    apply(&db, 10, 11)?;
    assert_eq!(scalar(&db, "SELECT count(*) FROM d1_migrations")?, 11);
    assert_eq!(
        scalar(
            &db,
            "SELECT CAST(group_number AS INTEGER) FROM chat_groups WHERE group_id='g' AND owner_muse_id='mb'"
        )?,
        number
    );
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_objects")?, 0);
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_refs")?, 0);
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_uploads")?, 0);
    assert_eq!(scalar(&db, "SELECT count(*) FROM personal")?, 3);
    drop(db);
    // The snapshot retains 0010's original numbers, even on a fresh upgrade.
    fs::copy(input.0.join("upgraded"), input.0.join("files")).unwrap();
    let restored = input.open("files")?;
    assert_eq!(scalar(&restored, "SELECT count(*) FROM d1_migrations")?, 10);
    assert_eq!(
        scalar(
            &restored,
            "SELECT count(*) FROM sqlite_schema WHERE name='file_objects'"
        )?,
        0
    );
    apply(&restored, 10, 11)?;
    assert_eq!(
        scalar(
            &restored,
            "SELECT CAST(group_number AS INTEGER) FROM chat_groups WHERE group_id='g'"
        )?,
        number
    );
    Ok(())
}

fn file_fixture() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, 11)?;
    db.execute_batch("UPDATE chat_groups SET owner_muse_id='ma';
        INSERT INTO chat_groups(group_id,group_name,owner_muse_id) VALUES('h','Target','mb');
        INSERT INTO memberships(group_id,muse_id,epoch) VALUES('h','mb','target');
        INSERT INTO file_objects(sha256,size,ready) VALUES(printf('%064d',1),0,1);
        INSERT INTO file_refs(file_ref,sha256,name,mime,detected_mime,size,group_id,uploader_muse_id,uploader_epoch,expires_at)
        VALUES('source',printf('%064d',1),'file','test','test',0,'g','ma','legacy',unixepoch()+3600)")?;
    Ok(db)
}

fn forward_file(db: &Connection, target_epoch: &str) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO file_forward_guard(source_ref,muse_id,epoch) VALUES('source','mb','legacy')",
        [],
    )?;
    tx.execute("INSERT INTO file_refs(file_ref,sha256,name,mime,detected_mime,size,group_id,uploader_muse_id,uploader_epoch,expires_at)
        VALUES('target',printf('%064d',1),'copy','test','test',0,'h','mb',?1,unixepoch()+3600)",[target_epoch])?;
    tx.commit()
}

const UPLOAD: &str = "INSERT INTO file_uploads(upload_id,multipart,sha256,size,group_id,uploader_muse_id,
    uploader_epoch,name,mime,detected_mime,chunk_size_bytes,expires_at)
    VALUES(?1,'test',printf('%064d',1),?2,'g','ma',?3,'file','test','test',8388608,unixepoch()+3600)";

fn claim(db: &Connection, sql: &str) -> Result<Vec<(String, String)>> {
    db.prepare(sql)?
        .query_map([], |row| Ok((row.get(0)?, row.get("lease")?)))?
        .collect()
}

#[test]
fn files_0011_forward_rechecks_both_memberships_and_source_lifetime() -> Result<()> {
    let db = file_fixture()?;
    assert!(forward_file(&db, "old-target").is_err());
    db.execute("UPDATE file_refs SET expires_at=unixepoch()", [])?;
    assert!(forward_file(&db, "target").is_err());
    db.execute("UPDATE file_refs SET pinned=1", [])?;
    db.execute(
        "DELETE FROM memberships WHERE group_id='g' AND muse_id='mb'",
        [],
    )?;
    assert!(forward_file(&db, "target").is_err());
    db.execute(
        "INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','mb','rejoined')",
        [],
    )?;
    assert!(forward_file(&db, "target").is_err());
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_refs")?, 1);
    Ok(())
}

#[test]
fn files_0011_expiry_respects_shared_pins_and_dissolution() -> Result<()> {
    let db = file_fixture()?;
    forward_file(&db, "target")?;
    db.execute(UPLOAD, ("done", 0, "legacy"))?;
    db.execute("UPDATE file_uploads SET file_ref='source',expires_at=1", [])?;
    assert_eq!(db.execute(cleanup::EXPIRE_RECEIPTS, [])?, 1);
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_refs")?, 2);
    db.execute(UPLOAD, ("still-recent", 0, "legacy"))?;
    db.execute("UPDATE file_uploads SET file_ref='source'", [])?;
    db.execute(
        "UPDATE file_refs SET expires_at=1,pinned=(group_id='h')",
        [],
    )?;
    assert_eq!(db.execute(cleanup::EXPIRE_REFS, [])?, 1);
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_uploads")?, 0);
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM file_refs WHERE group_id='h' AND pinned=1"
        )?,
        1
    );
    assert!(claim(&db, cleanup::CLAIM_OBJECTS)?.is_empty());
    db.execute(
        "UPDATE chat_groups SET dissolved_at=unixepoch() WHERE group_id='h'",
        [],
    )?;
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_refs")?, 0);
    assert_eq!(claim(&db, cleanup::CLAIM_OBJECTS)?.len(), 1);
    Ok(())
}

#[test]
fn file_cancellation_commits_with_receipt_and_preserves_collection_leases() -> Result<()> {
    let db = file_fixture()?;
    apply(&db, 11, MIGRATIONS.len())?;
    db.execute(UPLOAD, ("pending", 0, "legacy"))?;
    db.execute(UPLOAD, ("done", 0, "legacy"))?;
    db.execute(
        "UPDATE file_uploads SET file_ref='source' WHERE upload_id='done'",
        [],
    )?;
    assert_eq!(db.execute(cleanup::CANCEL_UPLOAD, ["pending", "mb"])?, 0);
    assert_eq!(db.execute(cleanup::CANCEL_UPLOAD, ["done", "ma"])?, 0);

    // A conflicting operation ID must not leave the session cancelled.
    let receipt = "INSERT INTO operations(muse_id,operation_id,fingerprint,response)
                   VALUES('ma',?1,'fingerprint','{}')";
    db.execute(receipt, ["taken"])?;
    let cancel = |operation| -> Result<()> {
        let tx = db.unchecked_transaction()?;
        assert_eq!(tx.execute(cleanup::CANCEL_UPLOAD, ["pending", "ma"])?, 1);
        tx.execute(receipt, [operation])?;
        tx.commit()
    };
    assert!(cancel("taken").is_err());
    assert!(claim(&db, cleanup::CLAIM_ABORTS)?.is_empty());
    cancel("fresh")?;

    let uploads = claim(&db, cleanup::CLAIM_ABORTS)?;
    assert_eq!(uploads.len(), 1);
    let (upload, lease) = &uploads[0];
    assert_eq!(upload, "pending");
    assert_eq!(db.execute(cleanup::CANCEL_UPLOAD, ["pending", "ma"])?, 0);
    assert!(claim(&db, cleanup::CLAIM_ABORTS)?.is_empty());
    assert_eq!(db.execute(cleanup::FINISH_ABORT, [upload, lease])?, 1);
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_uploads")?, 1);
    assert!(claim(&db, cleanup::CLAIM_OBJECTS)?.is_empty());
    Ok(())
}

#[test]
fn files_0011_revoke_or_expire_session_before_reclaiming_last_object() -> Result<()> {
    for action in [
        "DELETE FROM memberships WHERE group_id='g' AND muse_id='ma'",
        "UPDATE chat_groups SET dissolved_at=unixepoch() WHERE group_id='g'",
        "UPDATE file_uploads SET expires_at=unixepoch()",
    ] {
        let db = file_fixture()?;
        assert!(db.execute(UPLOAD, ("wrong-size", 1, "legacy")).is_err());
        assert!(db.execute(UPLOAD, ("stale", 0, "old")).is_err());
        db.execute(UPLOAD, ("new", 0, "legacy"))?;
        db.execute("DELETE FROM file_refs", [])?;
        assert!(claim(&db, cleanup::CLAIM_ABORTS)?.is_empty());
        assert!(claim(&db, cleanup::CLAIM_OBJECTS)?.is_empty());
        db.execute(action, [])?;
        let uploads = claim(&db, cleanup::CLAIM_ABORTS)?;
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].0, "new");
        assert!(claim(&db, cleanup::CLAIM_ABORTS)?.is_empty());
        assert!(claim(&db, cleanup::CLAIM_OBJECTS)?.is_empty());
        assert_eq!(db.execute(cleanup::FINISH_ABORT, ["new", "0"])?, 0);
        db.execute("UPDATE file_uploads SET retry_after=1", [])?;
        let retry = claim(&db, cleanup::CLAIM_ABORTS)?;
        assert_eq!(retry.len(), 1);
        assert_eq!(db.execute(cleanup::FINISH_ABORT, ["new", &retry[0].1])?, 1);
        let objects = claim(&db, cleanup::CLAIM_OBJECTS)?;
        assert_eq!(objects.len(), 1);
        assert!(claim(&db, cleanup::CLAIM_OBJECTS)?.is_empty());
        assert!(db.execute(UPLOAD, ("during-delete", 0, "legacy")).is_err());
        let sha = &objects[0].0;
        assert_eq!(db.execute(cleanup::FINISH_DELETE, [sha.as_str(), "0"])?, 0);
        db.execute("UPDATE file_objects SET lease_until=1", [])?;
        let retry = claim(&db, cleanup::CLAIM_OBJECTS)?;
        assert_eq!(retry.len(), 1);
        assert_eq!(db.execute(cleanup::FINISH_DELETE, [sha, &retry[0].1])?, 1);
        assert_eq!(
            scalar(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
            0
        );
    }
    Ok(())
}

#[test]
fn files_0011_claims_unfinished_orphans_in_bounded_batches() -> Result<()> {
    let db = file_fixture()?;
    for n in 2..=12 {
        db.execute(
            "INSERT INTO file_objects(sha256,size) VALUES(printf('%064d',?1),?2)",
            (n, 1_i64 << 34),
        )?;
    }
    assert_eq!(claim(&db, cleanup::CLAIM_OBJECTS)?.len(), 8);
    assert_eq!(claim(&db, cleanup::CLAIM_OBJECTS)?.len(), 3);
    assert!(claim(&db, cleanup::CLAIM_OBJECTS)?.is_empty());
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM file_objects WHERE collecting=0 AND lease_until IS NULL"
        )?,
        1
    );
    Ok(())
}

#[test]
fn files_0011_collector_excludes_live_writes_and_uses_due_indexes() -> Result<()> {
    let db = file_fixture()?;
    for (sql, index) in [
        (cleanup::EXPIRE_REFS, "file_expiry"),
        (cleanup::EXPIRE_RECEIPTS, "file_upload_expiry"),
        (cleanup::CLAIM_ABORTS, "file_upload_abort_due"),
        (cleanup::CLAIM_OBJECTS, "file_collect_due"),
    ] {
        let plan = db
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<Result<Vec<_>>>()?;
        assert!(plan.iter().any(|step| step.contains(index)), "{plan:?}");
    }
    db.execute("DELETE FROM file_refs", [])?;
    assert_eq!(claim(&db, cleanup::CLAIM_OBJECTS)?.len(), 1);
    assert!(db.execute(UPLOAD, ("busy", 0, "legacy")).is_err());
    assert!(
        db.execute(
            "INSERT INTO file_refs(file_ref,sha256,name,mime,detected_mime,size,
        group_id,uploader_muse_id,uploader_epoch,expires_at)
        VALUES('late',printf('%064d',1),'file','test','test',0,'g','ma','legacy',unixepoch()+1)",
            []
        )
        .is_err()
    );
    Ok(())
}

fn window(db: &Connection) -> Result<String> {
    db.query_row(
        "SELECT cycle_id FROM small_group_windows WHERE group_id='g'",
        [],
        |r| r.get(0),
    )
}

fn small_fixture() -> Result<Connection> {
    let db = file_fixture()?;
    apply(&db, 11, 12)?;
    Ok(db)
}

fn warn(db: &Connection, cycle: &str) -> Result<Vec<String>> {
    let tx = db.unchecked_transaction()?;
    let args = ["g", cycle];
    let mut recipients = tx
        .prepare(small_groups::WARN)?
        .query_map(args, |row| row.get(0))?
        .collect::<Result<Vec<_>>>()?;
    tx.execute(small_groups::MARK_MEMBERS, args)?;
    tx.execute(small_groups::MARK_WINDOW, args)?;
    tx.commit()?;
    recipients.sort();
    Ok(recipients)
}

const EXPIRE: &str = "INSERT INTO small_group_expiry_guard(group_id,cycle_id) VALUES('g',?)";
const JOIN_THIRD: &str = "INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','mc','third')";

#[test]
fn small_0012_backfills_live_groups_from_cutover_and_preserves_frozen_0011() -> Result<()> {
    let input = frozen_upgrade()?;
    let prior = input.open("upgraded")?;
    apply(&prior, 10, 11)?;
    prior.execute_batch(
        "INSERT INTO chat_groups(group_id,group_name) VALUES('empty','Empty');
         INSERT INTO memberships(group_id,muse_id) VALUES('two','ma'),('two','mc');
         UPDATE chat_groups SET dissolved_at=1 WHERE group_id='three';",
    )?;
    let number = scalar(
        &prior,
        "SELECT CAST(group_number AS INTEGER) FROM chat_groups WHERE group_id='g'",
    )?;
    drop(prior);
    fs::copy(input.0.join("upgraded"), input.0.join("small")).unwrap();
    let db = input.open("small")?;
    let cutover = scalar(&db, "SELECT unixepoch()")?;
    apply(&db, 11, 12)?;
    assert_eq!(scalar(&db, "SELECT count(*) FROM small_group_windows")?, 2);
    assert_eq!(
        db.query_row(
            "SELECT count(DISTINCT cycle_id) FROM small_group_windows
         WHERE group_id IN ('one','g') AND started_at BETWEEN ? AND unixepoch()
           AND warn_at=started_at+172800 AND dissolve_at=warn_at+259200
           AND next_at=warn_at AND warned_at IS NULL",
            [cutover],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
        0
    );
    assert_eq!(scalar(&db, "SELECT count(*) FROM personal")?, 3);
    assert_eq!(
        scalar(
            &db,
            "SELECT CAST(group_number AS INTEGER) FROM live_groups WHERE group_id='g'"
        )?,
        number
    );
    drop(db);
    fs::copy(input.0.join("upgraded"), input.0.join("small")).unwrap();
    let restored = input.open("small")?;
    assert_eq!(scalar(&restored, "SELECT count(*) FROM d1_migrations")?, 11);
    assert_eq!(
        scalar(
            &restored,
            "SELECT count(*) FROM sqlite_schema WHERE name='small_group_windows'"
        )?,
        0
    );
    assert_eq!(
        scalar(
            &restored,
            "SELECT CAST(group_number AS INTEGER) FROM chat_groups WHERE group_id='g'"
        )?,
        number
    );
    Ok(())
}

#[test]
fn small_0012_counts_only_continuous_time_below_three() -> Result<()> {
    let db = small_fixture()?;
    db.execute_batch(
        "DELETE FROM memberships WHERE group_id='g';
         INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','ma','creator');
         UPDATE small_group_windows SET started_at=unixepoch()-3600 WHERE group_id='g';",
    )?;
    let cycle = window(&db)?;
    let start = scalar(
        &db,
        "SELECT started_at FROM small_group_windows WHERE group_id='g'",
    )?;
    db.execute_batch(
        "INSERT INTO memberships(group_id,muse_id) VALUES('g','mb');
         UPDATE chat_groups SET owner_muse_id='mb',group_name='Renamed' WHERE group_id='g';
         DELETE FROM memberships WHERE muse_id='ma' AND group_id='g';
         INSERT INTO memberships(group_id,muse_id) VALUES('g','ma');",
    )?;
    assert_eq!(window(&db)?, cycle);
    assert_eq!(
        scalar(
            &db,
            "SELECT dissolve_at FROM small_group_windows WHERE group_id='g'"
        )?,
        start + 432000
    );
    db.execute(JOIN_THIRD, [])?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM small_group_windows WHERE group_id='g'"
        )?,
        0
    );
    db.execute("DELETE FROM memberships WHERE muse_id='mc'", [])?;
    assert_ne!(window(&db)?, cycle);
    assert!(
        scalar(
            &db,
            "SELECT started_at FROM small_group_windows WHERE group_id='g'"
        )? > start
    );
    assert!(warn(&db, &cycle)?.is_empty());
    db.execute("DELETE FROM memberships WHERE group_id='g'", [])?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM small_group_windows WHERE group_id='g'"
        )?,
        0
    );
    db.execute(
        "UPDATE chat_groups SET dissolved_at=unixepoch() WHERE group_id='h'",
        [],
    )?;
    assert_eq!(scalar(&db, "SELECT count(*) FROM small_group_windows")?, 0);
    Ok(())
}

#[test]
fn small_0012_warning_is_atomic_and_replay_safe_after_ack() -> Result<()> {
    let db = small_fixture()?;
    let cycle = window(&db)?;
    db.execute_batch(
        "INSERT INTO personal(recipient,seq,event_id,subtype,detail) VALUES('ma',1,'prior','client_update','{}');
         UPDATE small_group_windows SET started_at=unixepoch()-172740 WHERE group_id='g';",
    )?;
    assert!(warn(&db, &cycle)?.is_empty());
    db.execute(
        "UPDATE small_group_windows SET started_at=unixepoch()-172800 WHERE group_id='g'",
        [],
    )?;
    // A failed batch must not leave either an event or a delivery marker.
    {
        let tx = db.unchecked_transaction()?;
        let mut stmt = tx.prepare(small_groups::WARN)?;
        let rows = stmt
            .query_map(["g", &cycle], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 2);
        tx.execute(small_groups::MARK_MEMBERS, ["g", &cycle])?;
    }
    assert_eq!(scalar(&db, "SELECT count(*) FROM personal")?, 1);
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM memberships WHERE warned_cycle IS NOT NULL"
        )?,
        0
    );
    assert_eq!(warn(&db, &cycle)?, ["ma", "mb"]);
    assert!(warn(&db, &cycle)?.is_empty());
    assert_eq!(scalar(&db,"SELECT count(*) FROM personal p JOIN small_group_windows w USING(group_id)
        JOIN chat_groups g USING(group_id) JOIN memberships m ON m.group_id=g.group_id AND m.muse_id=p.recipient
        WHERE p.subtype='small_group_warning' AND p.seq=CASE WHEN p.recipient='ma' THEN 2 ELSE 1 END
          AND json_extract(p.detail,'$.group_number')=g.group_number AND json_extract(p.detail,'$.group_name')=g.group_name
          AND json_extract(p.detail,'$.member_count')=2 AND json_extract(p.detail,'$.min_members')=3
          AND json_extract(p.detail,'$.dissolve_at')=w.dissolve_at AND w.next_at=w.dissolve_at
          AND json_extract(p.detail,'$.recipient_epoch')=m.epoch AND json_extract(p.detail,'$.cycle_id')=w.cycle_id
          AND m.warned_cycle=w.cycle_id")?,2);
    db.execute("UPDATE personal SET acked_at=unixepoch(), detail='{}'", [])?;
    assert!(warn(&db, &cycle)?.is_empty());
    assert_eq!(scalar(&db, "SELECT count(*) FROM personal")?, 3);
    Ok(())
}

#[test]
fn small_0012_late_join_warns_only_new_members_and_new_cycles_warn_everyone() -> Result<()> {
    let db = small_fixture()?;
    let cycle = window(&db)?;
    db.execute_batch(
        "DELETE FROM memberships WHERE group_id='g' AND muse_id='mb';
         UPDATE small_group_windows SET started_at=unixepoch()-259200 WHERE group_id='g';",
    )?;
    let due = scalar(
        &db,
        "SELECT dissolve_at FROM small_group_windows WHERE group_id='g'",
    )?;
    assert_eq!(warn(&db, &cycle)?, ["ma"]);
    assert_eq!(
        scalar(
            &db,
            "SELECT json_extract(detail,'$.member_count') FROM personal"
        )?,
        1
    );
    db.execute_batch(
        "UPDATE personal SET acked_at=unixepoch(),detail='{}';
         INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','mb','joined');",
    )?;
    assert_eq!(
        scalar(
            &db,
            "SELECT next_at FROM small_group_windows WHERE group_id='g'"
        )?,
        due - 259200
    );
    assert_eq!(warn(&db, &cycle)?, ["mb"]);
    assert_eq!(
        scalar(
            &db,
            "SELECT next_at FROM small_group_windows WHERE group_id='g'"
        )?,
        due
    );
    db.execute_batch(
        "DELETE FROM memberships WHERE group_id='g' AND muse_id='mb';
         INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','mb','rejoined');",
    )?;
    assert_eq!(warn(&db, &cycle)?, ["mb"]);
    assert!(warn(&db, &cycle)?.is_empty());
    db.execute(JOIN_THIRD, [])?;
    db.execute_batch(
        "DELETE FROM memberships WHERE muse_id='mc';
         UPDATE small_group_windows SET started_at=unixepoch()-259200 WHERE group_id='g';",
    )?;
    let next = window(&db)?;
    assert_ne!(cycle, next);
    assert!(warn(&db, &cycle)?.is_empty());
    assert_eq!(warn(&db, &next)?, ["ma", "mb"]);
    Ok(())
}

#[test]
fn small_0012_forward_observes_source_deadline_before_cleanup() -> Result<()> {
    let db = small_fixture()?;
    db.execute(
        "UPDATE small_group_windows SET started_at=unixepoch()-432000 WHERE group_id='g'",
        [],
    )?;
    assert!(forward_file(&db, "target").is_err());
    assert_eq!(scalar(&db, "SELECT count(*) FROM file_refs")?, 1);
    forward_file(&small_fixture()?, "target")
}

#[test]
fn small_0012_exact_deadline_hides_group_and_fences_admission_and_stale_expiry() -> Result<()> {
    let db = small_fixture()?;
    let cycle = window(&db)?;
    assert!(db.execute(EXPIRE, [&cycle]).is_err());
    db.execute(JOIN_THIRD, [])?;
    assert!(db.execute(EXPIRE, [&cycle]).is_err());
    db.execute_batch(
        "DELETE FROM memberships WHERE muse_id='mc';
         UPDATE small_group_windows SET started_at=unixepoch()-432000 WHERE group_id='g';",
    )?;
    let next = window(&db)?;
    assert!(warn(&db, &next)?.is_empty());
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM live_groups WHERE group_id='g'")?,
        0
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM live_groups WHERE group_id='h'")?,
        1
    );
    assert!(db.execute(JOIN_THIRD, []).is_err());
    assert!(db.execute(EXPIRE, [&cycle]).is_err());
    db.execute(EXPIRE, [&next])?;
    db.execute_batch(
        "DELETE FROM memberships WHERE group_id='g';
         UPDATE chat_groups SET dissolved_at=unixepoch(),is_public=0 WHERE group_id='g';",
    )?;
    assert!(db.execute(EXPIRE, [&next]).is_err());
    assert!(db.execute(JOIN_THIRD, []).is_err());
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM small_group_windows WHERE group_id='g'"
        )?,
        0
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM file_refs WHERE group_id='g'")?,
        0
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM chat_groups WHERE group_id='g' AND group_number IS NOT NULL"
        )?,
        1
    );
    Ok(())
}

#[test]
fn small_0012_deadline_queue_is_indexed() -> Result<()> {
    let db = small_fixture()?;
    let plan = db
        .prepare(
            "EXPLAIN QUERY PLAN SELECT group_id,cycle_id FROM small_group_windows
        WHERE next_at<=unixepoch() ORDER BY next_at,group_id LIMIT 32",
        )?
        .query_map([], |r| r.get::<_, String>(3))?
        .collect::<Result<Vec<_>>>()?;
    assert!(
        plan.iter().any(|s| s.contains("small_groups_due")),
        "{plan:?}"
    );
    assert!(!plan.iter().any(|s| s.contains("TEMP B-TREE")), "{plan:?}");
    Ok(())
}

const PLAZA_PAGE: &str = include_str!("../src/plaza/page.sql");
const PLAZA_ACTIVITY: &str = include_str!("../src/plaza/activity.sql");

#[test]
fn plaza_0013_listing_is_explicit_and_never_reactivates_on_policy_or_deadline_changes() -> Result<()>
{
    let db = small_fixture()?;
    db.execute_batch("UPDATE chat_groups SET is_public=1,join_mode='open' WHERE group_id='g'")?;
    apply(&db, 12, MIGRATIONS.len())?;
    let count =
        || -> Result<usize> { Ok(db.prepare(PLAZA_PAGE)?.query_map([""], |_| Ok(()))?.count()) };
    let list = "UPDATE chat_groups SET plaza_listed=1 WHERE group_id='g'";
    assert_eq!(count()?, 0);
    assert!(
        db.execute(
            "INSERT INTO chat_groups(group_id,group_name,plaza_listed) VALUES('b','Test',1)",
            []
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE chat_groups SET plaza_listed=1 WHERE group_id='h'",
            []
        )
        .is_err()
    );
    for clause in ["is_public=0", "join_mode='approval'"] {
        db.execute(list, [])?;
        assert_eq!(count()?, 1);
        db.execute(
            &format!("UPDATE chat_groups SET {clause} WHERE group_id='g'"),
            [],
        )?;
        assert_eq!(count()?, 0);
        assert!(db.execute(list, []).is_err());
        db.execute(
            "UPDATE chat_groups SET is_public=1,join_mode='open' WHERE group_id='g'",
            [],
        )?;
        assert_eq!(count()?, 0);
    }
    db.execute(list, [])?;
    db.execute(
        "UPDATE small_group_windows SET started_at=unixepoch()-432000 WHERE group_id='g'",
        [],
    )?;
    assert_eq!(count()?, 0);
    db.execute(
        "UPDATE chat_groups SET dissolved_at=unixepoch() WHERE group_id='g'",
        [],
    )?;
    assert_eq!(
        scalar(
            &db,
            "SELECT plaza_listed FROM chat_groups WHERE group_id='g'"
        )?,
        0
    );
    assert!(db.execute(list, []).is_err());
    Ok(())
}

#[test]
fn plaza_0013_activity_is_distinct_and_scoped_to_the_current_membership() -> Result<()> {
    let db = small_fixture()?;
    apply(&db, 12, MIGRATIONS.len())?;
    db.execute_batch(
        "UPDATE chat_groups SET is_public=1,join_mode='open',plaza_listed=1 WHERE group_id='g'",
    )?;
    let now = scalar(&db, "SELECT unixepoch()/60")?;
    let totals = || {
        db.query_row(PLAZA_PAGE, [""], |r| {
            Ok((
                r.get::<_, i64>("member_count")?,
                r.get::<_, i64>("active_count")?,
            ))
        })
    };
    assert_eq!(totals()?, (2, 0));
    assert_eq!(
        db.execute(PLAZA_ACTIVITY, params!["g", "ma", "legacy", now])?,
        1
    );
    assert_eq!(
        db.execute(PLAZA_ACTIVITY, params!["g", "ma", "legacy", now])?,
        0
    );
    assert_eq!(
        db.execute(PLAZA_ACTIVITY, params!["g", "ma", "legacy", now - 1])?,
        0
    );
    assert_eq!(
        db.execute(PLAZA_ACTIVITY, params!["g", "mb", "legacy", now - 1440])?,
        1
    );
    assert_eq!(totals()?, (2, 1));
    db.execute(PLAZA_ACTIVITY, params!["g", "mb", "legacy", now - 1400])?;
    assert_eq!(totals()?, (2, 2));
    db.execute_batch(
        "DELETE FROM memberships WHERE group_id='g' AND muse_id='mb';
        INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','mb','new')",
    )?;
    assert_eq!(
        db.execute(PLAZA_ACTIVITY, params!["g", "mb", "legacy", now])?,
        0
    );
    assert_eq!(totals()?, (2, 1));
    Ok(())
}

#[test]
fn plaza_0013_indexed_pages_only_expose_public_fields() -> Result<()> {
    let db = small_fixture()?;
    apply(&db, 12, MIGRATIONS.len())?;
    for i in 0..27 {
        db.execute("INSERT INTO chat_groups(group_id,group_name,group_number,owner_muse_id,is_public,join_mode)
            VALUES(?,'Open',?,'ma',1,'open')",params![format!("test{i}"),format!("48{i:010}")])?;
    }
    db.execute(
        "UPDATE chat_groups SET plaza_listed=1 WHERE group_id LIKE 'test%'",
        [],
    )?;
    db.execute(DESIGNATE, ["test0"])?;
    let mut q = db.prepare(PLAZA_PAGE)?;
    assert_eq!(
        q.column_names(),
        [
            "group_number",
            "group_name",
            "description",
            "member_count",
            "active_count"
        ]
    );
    let mut numbers = |cursor: &str| {
        q.query_map([cursor], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>>>()
    };
    let page = numbers("")?;
    assert_eq!(page.len(), 25);
    let tail = numbers(&page[23])?;
    assert_eq!(tail.len(), 3);
    assert_eq!(tail[0], page[24]);
    assert_eq!(tail[2], "MuseLink");
    assert!(numbers(&tail[2])?.is_empty());
    let plan = db
        .prepare(&format!("EXPLAIN QUERY PLAN {PLAZA_PAGE}"))?
        .query_map([""], |r| r.get::<_, String>(3))?
        .collect::<Result<Vec<_>>>()?;
    assert!(
        plan.iter().any(|p| p.contains("groups_plaza_page")),
        "{plan:?}"
    );
    assert!(!plan.iter().any(|p| p.contains("TEMP B-TREE")), "{plan:?}");
    Ok(())
}

const OLD_APPLICATION: &str =
    "INSERT INTO join_applications(application_id,group_id,applicant_id,reason,expires_at,status)
     VALUES(?1,'g','mc','hello',unixepoch()+3600,'pending')";
const ANSWERED_APPLICATION: &str =
    "INSERT INTO join_applications(application_id,group_id,applicant_id,reason,expires_at,status,join_response)
     VALUES('app','g','mc','hello',unixepoch()+3600,'pending',?1)";
const OLD_AUDIT: &str =
    "INSERT INTO admission_audit(group_id,actor_id,op,result,subject_id,invite_id,application_id)
     VALUES('g',?1,?2,?3,'mc',?4,?5)";
const SET_QUESTION: &str = "UPDATE chat_groups SET join_question=?1 WHERE group_id='g'";
const MANUAL_TEXT: &str = r#"{"id":"q1","type":"text","prompt":"Why?","review":"manual"}"#;
const AUTO_CHOICE: &str = r#"{"id":"q2","type":"multiple","prompt":"Pick","review":"auto","options":["A","B","C"],"correct":[1,3]}"#;

fn admission_0013() -> Result<Connection> {
    let db = small_fixture()?;
    apply(&db, 12, 13)?;
    db.execute_batch(
        "UPDATE chat_groups SET is_public=1,join_mode='approval' WHERE group_id='g';
         INSERT INTO invitations(invite_id,group_id,inviter_id,inviter_epoch,target_id,status,expires_at)
         VALUES('invite','g','ma','legacy','mc','active',unixepoch()+3600)",
    )?;
    Ok(db)
}

#[test]
fn questions_0014_preserves_pending_reviews_and_legacy_writes() -> Result<()> {
    let db = admission_0013()?;
    db.execute(OLD_AUDIT, ["mc", "apply", "applied", "", "old"])?;
    db.execute(OLD_APPLICATION, ["old"])?;
    apply(&db, 13, 14)?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM live_groups g JOIN join_applications a USING(group_id)
            JOIN admission_audit u USING(application_id)
            WHERE g.join_question IS NULL AND a.join_response IS NULL AND u.question_id IS NULL
            AND a.status='pending' AND a.version=1 AND a.reason='hello'"
        )?,
        1
    );
    let tx = db.unchecked_transaction()?;
    tx.execute(OLD_AUDIT, ["ma", "application_decide", "joined", "", "old"])?;
    tx.execute(JOIN_THIRD, [])?;
    tx.rollback()?;
    db.execute_batch("UPDATE join_applications SET status='rejected'")?;
    db.execute(OLD_AUDIT, ["mc", "apply", "applied", "", "new"])?;
    db.execute(OLD_APPLICATION, ["new"])?;
    db.execute_batch(
        "UPDATE join_applications SET status='invalid' WHERE status='pending';
         UPDATE chat_groups SET join_mode='open' WHERE group_id='g'",
    )?;
    db.execute(OLD_AUDIT, ["mc", "join", "joined", "", ""])?;
    db.execute(OLD_AUDIT, ["mc", "invite_accept", "joined", "invite", ""])?;
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
        0
    );
    Ok(())
}

#[test]
fn questions_0014_requires_current_manual_snapshot_and_atomic_review_closure() -> Result<()> {
    let db = admission_0013()?;
    apply(&db, 13, 14)?;
    db.execute(SET_QUESTION, [MANUAL_TEXT])?;
    let tx = db.unchecked_transaction()?;
    tx.execute(OLD_AUDIT, ["mc", "apply", "applied", "", "old"])?;
    assert!(tx.execute(OLD_APPLICATION, ["old"]).is_err());
    tx.rollback()?;
    assert_eq!(scalar(&db, "SELECT count(*) FROM admission_audit")?, 0);
    let response = format!(r#"{{"question":{MANUAL_TEXT},"answer":"Hello"}}"#);
    for invalid in [
        response.replace("q1", "q0"),
        response.replace("Why?", "What?"),
        response.replace(r#""Hello""#, "[1]"),
        "{}".to_owned(),
    ] {
        assert!(db.execute(ANSWERED_APPLICATION, [invalid]).is_err());
    }
    db.execute(OLD_AUDIT, ["mc", "apply", "applied", "", "app"])?;
    db.execute(ANSWERED_APPLICATION, [&response])?;
    assert!(
        db.execute("UPDATE join_applications SET join_response=NULL", [])
            .is_err()
    );
    assert!(db.execute(SET_QUESTION, [AUTO_CHOICE]).is_err());
    let close =
        "UPDATE join_applications SET status='invalid',version=version+1 WHERE status='pending'";
    {
        let tx = db.unchecked_transaction()?;
        tx.execute(close, [])?;
        assert!(tx.execute(SET_QUESTION, ["{}"]).is_err());
        tx.rollback()?;
    }
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM join_applications WHERE status='pending' AND version=1"
        )?,
        1
    );
    let tx = db.unchecked_transaction()?;
    tx.execute(OLD_AUDIT, ["ma", "application_decide", "joined", "", "app"])?;
    tx.rollback()?;
    let tx = db.unchecked_transaction()?;
    tx.execute(close, [])?;
    tx.execute(SET_QUESTION, [AUTO_CHOICE])?;
    tx.commit()?;
    assert!(
        db.execute(OLD_AUDIT, ["ma", "application_decide", "joined", "", "app"])
            .is_err()
    );
    assert!(
        db.execute(
            "UPDATE chat_groups SET join_mode='open' WHERE group_id='g'",
            []
        )
        .is_err()
    );
    db.execute(
        "UPDATE chat_groups SET join_mode='open',join_question=NULL WHERE group_id='g'",
        [],
    )?;
    db.execute(OLD_AUDIT, ["mc", "join", "joined", "", ""])?;
    Ok(())
}

#[test]
fn questions_0014_checks_question_and_response_shapes_on_create_and_update() -> Result<()> {
    let db = admission_0013()?;
    apply(&db, 13, 14)?;
    let create = "INSERT INTO chat_groups(group_id,group_name,join_mode,join_question)
                  VALUES('new','New','approval',?1)";
    for invalid in [
        "null".to_owned(),
        MANUAL_TEXT.replace("manual", "auto"),
        AUTO_CHOICE.replace("auto", "manual"),
        AUTO_CHOICE.replace("[1,3]", "[]"),
        AUTO_CHOICE.replace(r#"["A","B","C"]"#, r#"["A"]"#),
        AUTO_CHOICE.replace(r#","correct":[1,3]"#, ""),
    ] {
        assert!(db.execute(create, [&invalid]).is_err(), "{invalid}");
        assert!(db.execute(SET_QUESTION, [&invalid]).is_err(), "{invalid}");
    }
    db.execute(create, [AUTO_CHOICE])?;
    let question =
        r#"{"id":"q3","type":"single","prompt":"Pick","review":"manual","options":["A","B"]}"#;
    db.execute(SET_QUESTION, [question])?;
    let answer = format!(r#"{{"question":{question},"answer":[1]}}"#);
    assert!(
        db.execute(ANSWERED_APPLICATION, [answer.replace("[1]", "[]")])
            .is_err()
    );
    db.execute(ANSWERED_APPLICATION, [&answer])?;
    Ok(())
}

#[test]
fn questions_0014_auto_requires_current_grade_and_rechecks_eligibility() -> Result<()> {
    let db = admission_0013()?;
    apply(&db, 13, 14)?;
    db.execute(SET_QUESTION, [AUTO_CHOICE])?;
    assert!(db.execute(OLD_APPLICATION, ["old"]).is_err());
    assert!(
        db.execute(OLD_AUDIT, ["mc", "apply", "applied", "", "old"])
            .is_err()
    );
    assert!(
        db.execute(OLD_AUDIT, ["mc", "invite_accept", "joined", "invite", ""])
            .is_err()
    );
    let graded = |actor: &str, op: &str, invite: &str, app: &str, id: &str| {
        db.execute("INSERT INTO admission_audit(group_id,actor_id,op,result,subject_id,invite_id,application_id,question_id)
                    VALUES('g',?1,?2,'joined','mc',?3,?4,?5)", [actor, op, invite, app, id])
    };
    graded("mc", "apply", "", "", "q2")?;
    assert!(graded("mc", "apply", "", "", "old").is_err());
    assert!(graded("mc", "apply", "", "app", "q2").is_err());
    assert!(graded("ma", "apply", "", "", "q2").is_err());
    assert!(graded("mc", "join", "", "", "q2").is_err());
    assert!(graded("mc", "invite_accept", "", "", "q2").is_err());
    db.execute_batch("UPDATE chat_groups SET is_public=0 WHERE group_id='g'")?;
    assert!(graded("mc", "apply", "", "", "q2").is_err());
    graded("mc", "apply", "invite", "", "q2")?;
    let accept = || graded("mc", "invite_accept", "invite", "", "q2");
    accept()?;
    for change in [
        "UPDATE chat_groups SET capacity=2",
        "INSERT INTO bans VALUES('g','mc')",
        "INSERT INTO invite_blocks VALUES('mc','ma')",
        "UPDATE invitations SET target_id='mb'",
        "UPDATE invitations SET status='revoked'",
        "UPDATE invitations SET expires_at=unixepoch()",
        "UPDATE small_group_windows SET started_at=unixepoch()-432000",
        JOIN_THIRD,
    ] {
        let tx = db.unchecked_transaction()?;
        tx.execute(change, [])?;
        assert!(accept().is_err(), "{change}");
        tx.rollback()?;
    }
    accept()?;
    Ok(())
}

#[test]
fn directory_0015_changes_are_atomic_private_and_coalesced() -> Result<()> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, 15)?;
    let revision = |muse: &str| {
        db.query_row(
            "SELECT revision FROM directory_clocks WHERE muse_id=?",
            [muse],
            |row| row.get::<_, i64>(0),
        )
    };
    assert_eq!((revision("ma")?, revision("mb")?), (1, 1));
    db.execute_batch(
        "UPDATE memberships SET last_post_minute=10,warned_cycle='done';
        UPDATE small_group_windows SET warned_at=unixepoch()",
    )?;
    assert_eq!((revision("ma")?, revision("mb")?), (1, 1));
    db.execute_batch("UPDATE memberships SET alias='personal',notify='mute' WHERE muse_id='ma'")?;
    assert_eq!((revision("ma")?, revision("mb")?), (2, 1));
    db.execute_batch("BEGIN; DELETE FROM memberships WHERE muse_id='ma'; ROLLBACK;")?;
    assert_eq!((revision("ma")?, revision("mb")?), (2, 1));
    db.execute_batch(
        "INSERT INTO memberships(group_id,muse_id) VALUES('g','mc');
        UPDATE chat_groups SET owner_muse_id='mb',description='new';
        DELETE FROM memberships WHERE muse_id='ma'",
    )?;
    assert_eq!(
        (revision("ma")?, revision("mb")?, revision("mc")?),
        (5, 4, 3)
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM directory_changes WHERE gone=1 AND muse_id='ma'"
        )?,
        1
    );
    db.execute_batch("INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','ma','next')")?;
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM directory_changes WHERE gone=0")?,
        3
    );
    assert_eq!(revision("ma")?, 6);
    db.execute_batch(
        "UPDATE chat_groups SET dissolved_at=unixepoch(),version=version+1;
        DELETE FROM memberships",
    )?;
    assert_eq!(
        (revision("ma")?, revision("mb")?, revision("mc")?),
        (7, 6, 5)
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM directory_changes WHERE gone=1")?,
        3
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
        0
    );
    Ok(())
}

#[test]
fn directory_0015_prunes_only_old_removals_and_uses_an_ordered_seek() -> Result<()> {
    let db = Connection::open_in_memory()?;
    legacy(&db)?;
    apply(&db, 3, 15)?;
    db.execute_batch(
        "WITH RECURSIVE ids(n) AS (
        SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<2100)
        INSERT INTO directory_dirty SELECT 'ma','old_'||n,1 FROM ids",
    )?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM directory_changes WHERE muse_id='ma' AND gone=1"
        )?,
        2048
    );
    assert_eq!(
        scalar(&db, "SELECT floor FROM directory_clocks WHERE muse_id='ma'")?,
        53
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM directory_changes WHERE group_id='g' AND gone=0"
        )?,
        2
    );
    assert_eq!(
        scalar(&db, "SELECT floor FROM directory_clocks WHERE muse_id='mb'")?,
        0
    );
    let plan = db
        .prepare(
            "EXPLAIN QUERY PLAN SELECT group_id,revision FROM directory_changes
        WHERE muse_id='ma' AND revision>53 ORDER BY revision LIMIT 129",
        )?
        .query_map([], |row| row.get::<_, String>(3))?
        .collect::<Result<Vec<_>>>()?;
    assert!(
        plan.iter()
            .any(|step| step.contains("muse_id=? AND revision>?")),
        "{plan:?}"
    );
    assert!(
        !plan.iter().any(|step| step.contains("TEMP B-TREE")),
        "{plan:?}"
    );
    Ok(())
}

const DESIGNATE: &str = "UPDATE chat_groups SET official_number='MuseLink' WHERE group_id=?";

#[test]
fn official_0016_one_public_number_replaces_but_never_releases_the_old_allocation() -> Result<()> {
    let db = small_fixture()?;
    apply(&db, 12, 15)?;
    db.execute_batch(
        "UPDATE chat_groups SET group_name='MuseLink Official',is_public=1,join_mode='open',plaza_listed=1",
    )?;
    let old: String = db.query_row(
        "SELECT group_number FROM chat_groups WHERE group_id='g'",
        [],
        |r| r.get(0),
    )?;
    apply(&db, 15, 16)?;
    let lookup = |number: &str| {
        db.query_row(
            "SELECT count(*) FROM live_groups WHERE public_number=?",
            [number],
            |r| r.get::<_, i64>(0),
        )
    };
    assert_eq!((lookup(&old)?, lookup("MuseLink")?), (1, 0));
    assert!(db.execute(
        "INSERT INTO chat_groups(group_id,group_name,official_number) VALUES('new','New','MuseLink')", []
    ).is_err());
    assert!(
        db.execute(
            "UPDATE chat_groups SET official_number='Other' WHERE group_id='g'",
            []
        )
        .is_err()
    );
    db.execute(DESIGNATE, ["g"])?;
    assert_eq!((lookup(&old)?, lookup("MuseLink")?), (0, 1));
    assert!(db.execute(DESIGNATE, ["h"]).is_err());
    assert!(
        db.execute(
            "UPDATE chat_groups SET official_number=NULL WHERE group_id='g'",
            []
        )
        .is_err()
    );
    db.execute_batch(
        "UPDATE chat_groups SET group_name='Renamed',owner_muse_id='mb' WHERE group_id='g';
         UPDATE chat_groups SET is_public=0 WHERE group_id='g'",
    )?;
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM live_groups WHERE group_id='g'
        AND public_number='MuseLink' AND plaza_listed=0"
        )?,
        1
    );
    db.execute_batch(
        "UPDATE chat_groups SET dissolved_at=unixepoch() WHERE group_id='g';
        DELETE FROM memberships WHERE group_id='g'",
    )?;
    assert_eq!(lookup("MuseLink")?, 0);
    assert!(db.execute(DESIGNATE, ["h"]).is_err());
    assert!(
        db.execute(
            "INSERT INTO chat_groups(group_id,group_name,group_number) VALUES('reuse','Reuse',?)",
            [&old]
        )
        .is_err()
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
        0
    );
    Ok(())
}

#[test]
fn official_0016_retires_warnings_and_keeps_countdowns_off_across_roster_changes() -> Result<()> {
    let db = small_fixture()?;
    db.execute_batch(
        "UPDATE small_group_windows SET started_at=unixepoch()-172800 WHERE group_id='g'",
    )?;
    let cycle = window(&db)?;
    assert_eq!(warn(&db, &cycle)?, ["ma", "mb"]);
    apply(&db, 12, 16)?;
    let clock = || {
        scalar(
            &db,
            "SELECT revision FROM directory_clocks WHERE muse_id='ma'",
        )
    };
    let before = clock()?;
    {
        let tx = db.unchecked_transaction()?;
        tx.execute(DESIGNATE, ["g"])?;
        assert_eq!(
            scalar(
                &tx,
                "SELECT count(*) FROM small_group_windows WHERE group_id='g'"
            )?,
            0
        );
        tx.rollback()?;
    }
    assert_eq!(window(&db)?, cycle);
    assert_eq!(clock()?, before);
    db.execute(DESIGNATE, ["g"])?;
    db.execute(DESIGNATE, ["g"])?;
    assert_eq!(clock()?, before + 1);
    assert_eq!(
        scalar(&db, "SELECT version FROM chat_groups WHERE group_id='g'")?,
        2
    );
    assert!(warn(&db, &cycle)?.is_empty());
    assert!(db.execute(EXPIRE, [&cycle]).is_err());
    // Keep sequence numbers intact. Only warnings whose cycle is still
    // current can leave the server's personal event stream.
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM personal WHERE subtype='small_group_warning'"
        )?,
        2
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM personal p JOIN small_group_windows w USING(group_id)
        WHERE p.subtype='small_group_warning' AND json_extract(p.detail,'$.cycle_id')=w.cycle_id"
        )?,
        0
    );
    db.execute(JOIN_THIRD, [])?;
    db.execute_batch(
        "DELETE FROM memberships WHERE group_id='g' AND muse_id<>'ma';
         INSERT INTO memberships(group_id,muse_id,epoch) VALUES('g','mb','new');
         DELETE FROM memberships WHERE group_id='g' AND muse_id='mb';",
    )?;
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM memberships WHERE group_id='g'")?,
        1
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM small_group_windows WHERE group_id='g'"
        )?,
        0
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM small_group_windows WHERE group_id='h'
        AND dissolve_at-started_at=432000 AND dissolve_at-warn_at=259200"
        )?,
        1
    );
    db.execute_batch(
        "UPDATE small_group_windows SET started_at=unixepoch()-432000 WHERE group_id='h'",
    )?;
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM live_groups WHERE group_id='g'")?,
        1
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM live_groups WHERE group_id='h'")?,
        0
    );
    Ok(())
}
