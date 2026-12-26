use super::*;
use muselink_auth::directory::DIRECTORY_PAGE_SIZE;

fn group(id: &str, epoch: &str) -> Value {
    json!({"group_id":id,"epoch":epoch,"group_name":"Été","notify":"all","live_after":0})
}

fn page(after: i64, next: i64, base: i64, more: bool, groups: Value, removed: Value) -> Value {
    let mut body = json!({
        "op":"sync","muse_id":"m","directory_after":after,"directory_next":next,
        "directory_base":base,"directory_more":more,"groups":groups,"removed":removed
    });
    if !more {
        body["events"] = json!([]);
        body["pending_action_ids"] = json!([]);
        body["more"] = json!(false);
    }
    body
}

async fn first(db: &Inbox) -> Result<()> {
    let initial = page(
        0,
        2,
        2,
        false,
        json!([group("a", "e"), group("b", "b1")]),
        json!([]),
    );
    let update = db.commit_directory(initial, HashMap::new(), false).await?;
    assert!(update.replace);
    assert_eq!(update.routes.len(), 2);
    db.enqueue_live(
        "a",
        "e",
        json!({"group_id":"a","seq":1,"epoch":"e","msg_id":"m1","delivery":"realtime","mentioned":true}),
    )
    .await?;
    db.queue_post("a", "e", &json!({"type":"post","client_msg_id":"p"}))
        .await?;
    Ok(())
}

#[tokio::test]
async fn interrupted_baseline_restarts_then_publishes_only_at_terminal_event_commit() -> Result<()>
{
    let home = tempfile::tempdir()?;
    let file = home.path().join("inbox.db");
    let initial = page(0, 1, 3, true, json!([group("a", "e")]), json!([]));
    let mut terminal = page(
        1,
        3,
        3,
        false,
        json!([group("a", "e"), group("b", "b1")]),
        json!([]),
    );
    let heads = |head| HashMap::from([("a".to_owned(), head)]);
    {
        let db = Inbox::open(&file)?;
        db.stage_directory(initial.clone(), heads(5)).await?;
        assert_eq!(db.personal_cursor().await?, None);
        assert_eq!(db.membership_epoch("a").await?, None);
        assert!(db.stage_directory(initial, heads(6)).await.is_err());
    }
    let db = Inbox::open(&file)?;
    assert_eq!(db.directory_cursor().await?, (1, 3));
    for (key, value) in [
        ("muse_id", json!("other")),
        ("directory_base", json!(4)),
        ("events", json!([{"seq":2,"acked":true}])),
    ] {
        let mut bad = terminal.clone();
        bad[key] = value;
        assert!(db.commit_directory(bad, heads(7), false).await.is_err());
        assert_eq!(db.directory_cursor().await?, (1, 3));
        assert_eq!(db.personal_cursor().await?, None);
        assert_eq!(db.membership_epoch("a").await?, None);
    }
    terminal["events"] = json!([{"seq":1,"acked":true}]);
    let update = db.commit_directory(terminal, heads(9), false).await?;
    assert_eq!(update.routes.len(), 2);
    assert_eq!(db.directory_cursor().await?, (3, 0));
    assert_eq!(db.personal_cursor().await?, Some(1));
    assert_eq!(db.cursor("a").await?, 5);
    Ok(())
}

#[tokio::test]
async fn deltas_coalesce_changes_fence_rejoins_and_preserve_unrelated_queues() -> Result<()> {
    let db = Inbox::open(":memory:".as_ref())?;
    first(&db).await?;
    let changed = page(2, 3, 0, true, json!([group("c", "c1")]), json!([]));
    db.stage_directory(changed, HashMap::new()).await?;
    assert_eq!(db.membership_epoch("c").await?, None);
    let tail = page(3, 5, 0, false, json!([group("c", "c2")]), json!(["b"]));
    let delta = db.commit_directory(tail, HashMap::new(), false).await?;
    assert!(!delta.replace);
    assert_eq!(delta.removed, ["b"]);
    assert_eq!(
        delta.routes,
        HashMap::from([("c".to_owned(), "c2".to_owned())])
    );
    assert_eq!(db.membership_epoch("b").await?, None);
    assert_eq!(db.count(None).await?, 1);
    assert!(db.next_post("a", "e").await?.is_some());
    let empty = page(5, 5, 0, false, json!([]), json!([]));
    let unchanged = db
        .commit_directory(empty.clone(), HashMap::new(), false)
        .await?;
    assert!(unchanged.routes.is_empty() && unchanged.removed.is_empty());
    let reconnect = db.commit_directory(empty, HashMap::new(), true).await?;
    assert!(reconnect.replace && reconnect.routes.len() == 2);
    let leave = page(5, 7, 0, true, json!([group("c", "c3")]), json!(["a"]));
    db.stage_directory(leave, HashMap::new()).await?;
    let mut rejoin = page(7, 9, 0, false, json!([group("a", "new")]), json!(["c"]));
    rejoin["events"] = json!([{"seq":2,"acked":true}]);
    assert!(
        db.commit_directory(rejoin.clone(), HashMap::new(), false)
            .await
            .is_err()
    );
    assert_eq!(db.cursor("a").await?, 1);
    assert_eq!(db.count(None).await?, 1);
    assert!(db.next_post("a", "e").await?.is_some());
    rejoin["events"] = json!([{"seq":1,"acked":true}]);
    let final_delta = db.commit_directory(rejoin, HashMap::new(), false).await?;
    assert_eq!(final_delta.removed, ["c"]);
    assert_eq!(db.membership_epoch("a").await?.as_deref(), Some("new"));
    assert_eq!(db.cursor("a").await?, 0);
    assert_eq!(db.count(None).await?, 0);
    assert!(db.next_post("a", "new").await?.is_none());
    db.with(|db| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM post_outbox", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn reset_and_legacy_fallback_cannot_reuse_partial_changes() -> Result<()> {
    let db = Inbox::open(":memory:".as_ref())?;
    first(&db).await?;
    db.stage_directory(page(2, 3, 0, true, json!([]), json!(["a"])), HashMap::new())
        .await?;
    db.reset_directory().await?;
    assert_eq!(db.directory_cursor().await?, (0, 0));
    assert_eq!(db.count(None).await?, 1);
    assert!(db.next_post("a", "e").await?.is_some());
    db.commit_directory(
        page(0, 8, 8, false, json!([group("a", "e")]), json!([])),
        HashMap::new(),
        false,
    )
    .await?;
    assert_eq!(db.membership_epoch("b").await?, None);
    assert_eq!(db.cursor("a").await?, 1);
    db.stage_directory(page(8, 9, 0, true, json!([]), json!(["a"])), HashMap::new())
        .await?;
    let legacy = serde_json::from_value(page(0, 0, 0, false, json!([group("a", "e")]), json!([])))?;
    db.reconcile(legacy, HashMap::new()).await?;
    assert_eq!(db.directory_cursor().await?, (0, 0));
    assert_eq!(db.count(None).await?, 1);
    assert!(db.next_post("a", "e").await?.is_some());
    let empty = page(0, 0, 0, false, json!([]), json!([]));
    db.commit_directory(empty, HashMap::new(), false).await?;
    assert_eq!(db.count(None).await?, 0);
    assert_eq!(db.membership_epoch("a").await?, None);
    Ok(())
}

#[tokio::test]
async fn keyset_filters_unicode_exact_numbers_and_deadlines_before_limiting() -> Result<()> {
    let db = Inbox::open(":memory:".as_ref())?;
    first(&db).await?;
    let mut a = group("a", "e");
    a["alias"] = json!("CAFÉ");
    a["group_number"] = json!("123456789012");
    let mut expired = group("aa", "x");
    expired["small_group"] = json!({"cycle_id":"old","dissolve_at":1});
    db.commit_directory(
        page(2, 4, 0, false, json!([a, expired]), json!([])),
        HashMap::new(),
        false,
    )
    .await?;
    for request in [
        json!({"query":"café"}),
        json!({"group_number":123456789012_i64}),
        json!({"group_id":"a"}),
        json!({"query":"123456789012"}),
    ] {
        let found = db.directory_page(request, String::new(), 1).await?;
        assert_eq!(found["groups"][0]["group_id"], "a");
        assert_eq!(found["groups"][0]["unread_count"], 1);
        assert_eq!(found["groups"][0]["mention_count"], 1);
        assert!(found["next_after_group_id"].is_null());
    }
    let query = json!({"query":" ÉTÉ "});
    let first = db.directory_page(query.clone(), String::new(), 1).await?;
    assert_eq!(first["next_after_group_id"], "a");
    let second = db.directory_page(query, "a".into(), 1).await?;
    assert_eq!(second["groups"][0]["group_id"], "b");
    assert!(second["next_after_group_id"].is_null());
    assert_eq!(db.membership_epoch("a").await?.as_deref(), Some("e"));
    Ok(())
}

#[tokio::test]
async fn official_number_replaces_the_cached_number_and_clears_the_deadline() -> Result<()> {
    let db = Inbox::open(":memory:".as_ref())?;
    first(&db).await?;
    let mut a = group("a", "e");
    a["group_number"] = json!("123456789012");
    a["small_group"] = json!({"cycle_id":"old","dissolve_at":4_000_000_000_i64});
    let mut b = group("b", "b1");
    b["group_name"] = json!("MuseLink Official");
    b["group_number"] = json!("234567890123");
    db.commit_directory(
        page(2, 4, 0, false, json!([a, b]), json!([])),
        HashMap::new(),
        false,
    )
    .await?;
    let old = json!({"group_number":"123456789012"});
    assert_eq!(
        db.directory_page(old.clone(), String::new(), 1).await?["groups"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    a["group_number"] = json!("MuseLink");
    a["is_official"] = json!(true);
    a["small_group"] = Value::Null;
    let delta = db
        .commit_directory(
            page(4, 5, 0, false, json!([a]), json!([])),
            HashMap::new(),
            false,
        )
        .await?;
    assert_eq!(delta.changed_windows, ["a"]);
    assert_eq!(
        db.directory_page(old, String::new(), 1).await?["groups"],
        json!([])
    );
    let found = db
        .directory_page(json!({"group_number":"MuseLink"}), String::new(), 1)
        .await?;
    let official = &found["groups"][0];
    assert_eq!(official["group_id"], "a");
    assert_eq!(official["group_number"], "MuseLink");
    assert_eq!(official["is_official"], true);
    assert_eq!(official["small_group"], Value::Null);
    assert_eq!(official["unread_count"], 1);
    assert!(found["next_after_group_id"].is_null());
    assert!(db.next_post("a", "e").await?.is_some());
    let next = db
        .directory_page(json!({"query":"MuseLink"}), "a".into(), 1)
        .await?;
    assert_eq!(next["groups"][0]["group_id"], "b");
    assert_ne!(next["groups"][0]["is_official"], true);
    Ok(())
}

#[tokio::test]
async fn complete_directory_over_eight_mib_is_read_in_bounded_pages() -> Result<()> {
    let db = Inbox::open(":memory:".as_ref())?;
    const TOTAL: usize = DIRECTORY_PAGE_SIZE * 40;
    let mut bytes = 0;
    for start in (0..TOTAL).step_by(DIRECTORY_PAGE_SIZE) {
        let end = start + DIRECTORY_PAGE_SIZE;
        let rows = (start..end)
            .map(|idx| {
                let mut row = group(&format!("g_{idx:06}"), "e");
                row["description"] = json!("🌕".repeat(120));
                row["announcement"] = json!("🌕".repeat(300));
                row
            })
            .collect::<Vec<_>>();
        let part = page(
            start as i64,
            end as i64,
            TOTAL as i64,
            end < TOTAL,
            Value::Array(rows),
            json!([]),
        );
        let encoded = part.to_string().len();
        assert!(encoded < 512 * 1024);
        bytes += encoded;
        if end < TOTAL {
            db.stage_directory(part, HashMap::new()).await?;
        } else {
            let result = db.commit_directory(part, HashMap::new(), false).await?;
            assert_eq!(result.routes.len(), TOTAL);
        }
    }
    assert!(bytes > 8 * 1024 * 1024);
    let mut after = String::new();
    let mut count = 0;
    loop {
        let result = db
            .directory_page(json!({"op":"groups"}), after, 100)
            .await?;
        let groups = result["groups"].as_array().unwrap();
        assert!(groups.len() <= 100);
        for item in groups {
            assert_eq!(item["group_id"], format!("g_{count:06}"));
            count += 1;
        }
        if let Some(next) = result["next_after_group_id"].as_str() {
            after = next.to_owned();
        } else {
            break;
        }
    }
    assert_eq!(count, TOTAL);
    Ok(())
}
