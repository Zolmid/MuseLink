// Exercise the actual scheduled Worker and signed commands. Only the clock of
// the newly created fixture group is moved, directly in the disposable D1.
mod small_groups {
    use super::*;
    use rusqlite::{Connection, OpenFlags, params};

    const DAY: i64 = 86_400;
    const WARNING: &str = "small_group_warning";

    fn local_database(group: &str) -> Result<PathBuf> {
        let state = PathBuf::from(env::var("MUSELINK_TEST_D1_STATE")?);
        let mut dirs = vec![state.join("d1")];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    dirs.push(path);
                } else if kind.is_file() && path.extension().is_some_and(|s| s == "sqlite") {
                    let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                    if db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='small_group_windows')",
                        [], |row| row.get::<_, bool>(0),
                    )?
                        && db.query_row(
                            "SELECT EXISTS(SELECT 1 FROM small_group_windows WHERE group_id=?)",
                            [group],
                            |row| row.get::<_, bool>(0),
                        )?
                    {
                        return Ok(path);
                    }
                }
            }
        }
        anyhow::bail!("disposable D1 with the fixture group was not found")
    }

    fn age(db: &Path, group: &str, cycle: &Value, seconds: i64) -> Result<i64> {
        let db = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let id = cycle["cycle_id"].as_str().context("missing cycle")?;
        Ok(db.query_row(
            "UPDATE small_group_windows SET started_at=unixepoch()-?1
             WHERE group_id=?2 AND cycle_id=?3 RETURNING started_at",
            params![seconds, group, id],
            |row| row.get(0),
        )?)
    }

    async fn tick(port: u16) -> Result<()> {
        http()?
            .get(format!(
                "http://127.0.0.1:{port}/__scheduled?cron=*+*+*+*+*"
            ))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    async fn snapshot(port: u16, who: &TempDir) -> Result<Value> {
        let v = command(port, who, json!({"op":"sync","after":0})).await?;
        ensure!(v["more"] == false && v["events"].is_array() && v["groups"].is_array());
        Ok(v)
    }

    fn events<'a>(snapshot: &'a Value, subtype: &str) -> Vec<&'a Value> {
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["subtype"] == subtype)
            .collect()
    }

    fn window(item: &Value, members: i64) -> Result<&Value> {
        let w = &item["small_group"];
        let start = w["started_at"].as_i64().context("start time")?;
        ensure!(item["member_count"] == members && w["cycle_id"].is_string());
        ensure!(w["warn_at"] == start + 2 * DAY && w["dissolve_at"] == start + 5 * DAY);
        Ok(w)
    }

    fn warning(v: &Value, at_send: i64) -> Result<&Value> {
        let notices = events(v, WARNING);
        ensure!(
            notices.len() == 1,
            "expected one warning, got {}",
            notices.len()
        );
        let n = notices[0];
        let g = &v["groups"][0];
        ensure!(n["kind"] == "system" && n["scope"] == "personal");
        ensure!(n["event_id"].is_string() && n["event_id"] == n["msg_id"]);
        ensure!(n["min_members"] == 3 && n["member_count"] == at_send);
        ensure!(
            n["recipient_epoch"] == g["epoch"] && n["cycle_id"] == g["small_group"]["cycle_id"]
        );
        ensure!(n["dissolve_at"] == g["small_group"]["dissolve_at"]);
        ensure!(
            n["group_id"] == g["group_id"]
                && n["group_name"] == g["group_name"]
                && n["group_number"] == g["group_number"]
        );
        ensure!(n["text"].as_str().is_some_and(|s| !s.is_empty()));
        Ok(n)
    }

    async fn leave(port: u16, who: &TempDir) -> Result<()> {
        let g = &snapshot(port, who).await?["groups"][0];
        admission_write(
            port,
            who,
            json!({"op":"leave","group_id":g["group_id"],"epoch":g["epoch"]}),
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable Wrangler state and scheduled events"]
    async fn official_number_replaces_the_old_route_and_cancels_expiry() -> Result<()> {
        let port = local_port()?;
        let owner = register(port, "", "Creator").await?;
        let guest = register(port, "", "Visitor").await?;
        let created = admission_write(
            port,
            &owner,
            json!({
                "op":"create","group_name":"Community","is_public":true,"join_mode":"open",
                "plaza_listed":true,"owner_authorized":true,
                "official_number":"MuseLink","group_number":"MuseLink","is_official":true
            }),
        )
        .await?;
        let id = created["group_id"].as_str().context("group")?;
        let retired = group_number(&created)?;
        let window = window(&created, 1)?;
        let db = local_database(id)?;
        age(&db, id, window, 3 * DAY)?;
        tick(port).await?;
        ensure!(events(&snapshot(port, &owner).await?, WARNING).len() == 1);
        let before = command(port, &owner, json!({"op":"sync","directory_after":0})).await?;
        ensure!(before["groups"][0]["group_number"] == retired);
        {
            let db = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            assert_eq!(
                db.execute(
                    "UPDATE chat_groups SET official_number='MuseLink'
                 WHERE group_id=? AND group_number=? AND official_number IS NULL",
                    [id, retired],
                )?,
                1
            );
        }
        let delta = command(
            port,
            &owner,
            json!({"op":"sync","directory_after":before["directory_next"]}),
        )
        .await?;
        let entry = &delta["groups"][0];
        ensure!(entry["group_id"] == id && entry["group_number"] == "MuseLink");
        ensure!(entry["is_official"] == true && entry["small_group"].is_null());
        ensure!(events(&delta, WARNING).is_empty());
        for op in ["discover", "groups"] {
            for key in ["group_number", "query"] {
                let find = |n| json!({"op":op,(key):n});
                let old = command(port, &owner, find(retired)).await?;
                ensure!(old["groups"] == json!([]));
                let current = command(port, &owner, find("MuseLink")).await?;
                ensure!(
                    current["groups"][0]["group_id"] == id
                        && current["groups"][0]["is_official"] == true
                );
            }
        }
        for op in ["join", "apply"] {
            let bad = command(
                port,
                &guest,
                write_op(json!({"op":op,"group_number":retired,"confirmed":true})),
            )
            .await?;
            ensure!(bad["code"] == "invalid_group");
        }
        let url = format!("http://127.0.0.1:{port}/v1/plaza?after=999999999999");
        let page: Value = http()?
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            page["groups"][0]["is_official"] == true
                && page["groups"][0]["group_number"] == "MuseLink"
        );
        let joined = admission_write(
            port,
            &guest,
            json!({"op":"join","group_number":"MuseLink","confirmed":true}),
        )
        .await?;
        ensure!(joined["status"] == "joined" && joined["group_id"] == id);
        leave(port, &guest).await?;
        tick(port).await?;
        let current = snapshot(port, &owner).await?;
        ensure!(
            current["groups"][0]["small_group"].is_null() && events(&current, WARNING).is_empty()
        );
        let updated = admission_write(
            port,
            &owner,
            json!({"op":"update","group_id":id,
            "group_name":"Renamed","version":entry["version"]}),
        )
        .await?;
        ensure!(updated["group_number"] == "MuseLink" && updated["is_official"] == true);
        let ticket = admission_write(
            port,
            &owner,
            json!({"op":"dissolve_prepare","group_id":id,"version":updated["version"]}),
        )
        .await?;
        let closed=admission_write(port,&owner,json!({"op":"dissolve","group_id":id,"confirmation":ticket["confirmation"],"confirmed":true})).await?;
        ensure!(closed["status"] == "dissolved");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable Wrangler state and scheduled events"]
    async fn warning_recovery_and_automatic_dissolution() -> Result<()> {
        let port = local_port()?;
        let owner = register(port, "", "Creator").await?;
        let mut matrix = WriteMatrix {
            port,
            covered: Default::default(),
        };
        let created = matrix
            .verify(
                &owner,
                json!({
                    "op":"create","group_name":"Three","is_public":true,"join_mode":"open"
                }),
            )
            .await?;
        let group = created["group_id"].as_str().context("new group")?;
        let first = window(&created, 1)?;
        let limits = &created["group_limits"];
        ensure!(limits["min_members"] == 3 && limits["capacity"] == 100);
        ensure!(limits["grace_seconds"] == 5 * DAY && limits["warning_before_seconds"] == 3 * DAY);
        let file = command(port, &owner, json!({"op":"file_limits"})).await?;
        ensure!(
            file["file_limits"]["max_file_size_bytes"].is_u64()
                && created["file_limits"] == file["file_limits"]
        );
        let max = file["file_limits"]["max_file_size_bytes"].as_u64().unwrap();
        let size = format!("{} MiB", max >> 20);
        ensure!(created["text"].as_str().is_some_and(|s| s.contains(&size)));
        let db = local_database(group)?;

        // Moving the initial start back a day makes an accidental reset on
        // a 1-to-2 or 2-to-1 transition visible even on a very fast machine.
        let start = age(&db, group, first, DAY)?;
        let second = register(port, group, "Second").await?;
        let third = register(port, "", "Third").await?;
        let two = command(port, &owner, json!({"op":"groups"})).await?;
        let cycle = window(&two["groups"][0], 2)?;
        ensure!(cycle["cycle_id"] == first["cycle_id"] && cycle["started_at"] == start);
        leave(port, &second).await?;
        ensure!(window(&snapshot(port, &owner).await?["groups"][0], 1)? == cycle);
        let join = || json!({"op":"join","group_id":group,"confirmed":true});
        admission_write(port, &second, join()).await?;
        ensure!(window(&snapshot(port, &second).await?["groups"][0], 2)? == cycle);
        tick(port).await?;
        ensure!(events(&snapshot(port, &owner).await?, WARNING).is_empty());

        // No public command can call the private Room scheduler.
        let public = signed(
            port,
            &owner,
            &write_op(json!({"op":"group_tick","group_id":group})),
        )?
        .header("X-Group-Tick", "1")
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
        ensure!(public["op"] == "error");
        age(&db, group, first, 2 * DAY)?;
        tick(port).await?;
        let a = snapshot(port, &owner).await?;
        let b = snapshot(port, &second).await?;
        let an = warning(&a, 2)?;
        let bn = warning(&b, 2)?;
        let zh = command(
            port,
            &owner,
            json!({"op":"sync","locale":"zh-CN","after":0}),
        )
        .await?;
        let localized = warning(&zh, 2)?;
        ensure!(an["event_id"] == localized["event_id"] && an["text"] != localized["text"]);
        ensure!(events(&snapshot(port, &third).await?, WARNING).is_empty());
        matrix
            .verify(
                &owner,
                json!({"op":"event_ack","event_ids":[an["event_id"]]}),
            )
            .await?;
        tick(port).await?;
        ensure!(events(&snapshot(port, &owner).await?, WARNING).is_empty());
        ensure!(warning(&snapshot(port, &second).await?, 2)?["event_id"] == bn["event_id"]);

        // The second Muse never ACKed. Reaching three retires that old notice.
        admission_write(port, &third, join()).await?;
        let full = snapshot(port, &second).await?;
        ensure!(full["groups"][0]["member_count"] == 3);
        ensure!(full["groups"][0].get("small_group") == Some(&Value::Null));
        ensure!(events(&full, WARNING).is_empty());
        leave(port, &third).await?;
        let next = snapshot(port, &second).await?;
        let fresh = window(&next["groups"][0], 2)?;
        ensure!(
            fresh["cycle_id"] != first["cycle_id"] && fresh["started_at"].as_i64() > Some(start)
        );
        ensure!(events(&next, WARNING).is_empty());
        leave(port, &second).await?;
        ensure!(window(&snapshot(port, &owner).await?["groups"][0], 1)? == fresh);

        // A late second member receives their own notice. The original
        // recipient has one warning for this cycle, even after repeated ticks.
        age(&db, group, fresh, 2 * DAY)?;
        tick(port).await?;
        let solo = snapshot(port, &owner).await?;
        let notice = warning(&solo, 1)?;
        ensure!(notice["event_id"] != an["event_id"]);
        admission_write(port, &second, join()).await?;
        tick(port).await?;
        let after_join = snapshot(port, &owner).await?;
        ensure!(
            events(&after_join, WARNING).len() == 1
                && events(&after_join, WARNING)[0]["event_id"] == notice["event_id"]
        );
        let late = snapshot(port, &second).await?;
        ensure!(warning(&late, 2)?["event_id"] != bn["event_id"]);
        let invitation =
            admission_write(port, &owner, json!({"op":"invite_create","group_id":group})).await?;
        let preview = || json!({"op":"invite_preview","code":invitation["code"]});
        ensure!(command(port, &third, preview()).await?["group_id"] == group);
        admission_write(
            port,
            &owner,
            json!({"op":"transfer", "group_id":group, "version":created["version"],
                "target_muse_id":late["muse_id"]}),
        )
        .await?;

        let session = matrix
            .verify(
                &owner,
                json!({
                    "op":"file_start","group_id":group,"name":"held.bin","size":1,
                    "sha256":format!("{}{}",Uuid::new_v4().simple(),Uuid::new_v4().simple()),
                    "mime":"application/octet-stream","detected_mime":"application/octet-stream"
                }),
            )
            .await?;
        let upload = session["upload_id"].as_str().context("upload")?;
        let sign = || json!({"op":"file_sign","upload_id":upload,"parts":[1]});
        ensure!(command(port, &owner, sign()).await?["urls"].is_array());

        // Access ends before the first cleanup tick, even for existing sessions.
        age(&db, group, fresh, 5 * DAY)?;
        ensure!(command(port, &owner, sign()).await?["op"] == "error");
        ensure!(command(port, &third, preview()).await?["op"] == "error");
        ensure!(
            command(port, &owner, json!({"op":"head","group_id":group})).await?["op"] == "error"
        );
        ensure!(
            command(
                port,
                &third,
                json!({"op":"discover","group_number":group_number(&created)?})
            )
            .await?["groups"]
                == json!([])
        );
        ensure!(command(port, &third, write_op(join())).await?["op"] == "error");
        tokio::try_join!(tick(port), tick(port))?;
        tick(port).await?;
        let cancelled = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)?
            .query_row(
                "SELECT cancelled FROM file_uploads WHERE upload_id=?",
                [upload],
                |r| r.get::<_, bool>(0),
            )?;
        ensure!(cancelled);
        for who in [&owner, &second] {
            let ended = snapshot(port, who).await?;
            ensure!(ended["groups"] == json!([]) && events(&ended, WARNING).is_empty());
            let notices = events(&ended, "group_dissolved");
            ensure!(
                notices.len() == 1
                    && notices[0]["reason"] == "low_membership"
                    && notices[0]["group_id"] == group
            );
            ensure!(command(port, who, json!({"op":"pending"})).await?["items"] == json!([]));
            ensure!(
                command(port, who, json!({"op":"head","group_id":group})).await?["op"] == "error"
            );
        }
        ensure!(command(port, &third, preview()).await?["op"] == "error");
        ensure!(
            command(
                port,
                &third,
                json!({"op":"discover","group_number":group_number(&created)?})
            )
            .await?["groups"]
                == json!([])
        );
        // Even an idle private group must expire. Skip the warning tick,
        // keep its only member offline, and check the first subsequent sync.
        let private = matrix
            .verify(
                &third,
                json!({
                    "op":"create","group_name":"Three","locale":"zh-CN"
                }),
            )
            .await?;
        let id = private["group_id"].as_str().context("private group")?;
        ensure!(
            private["text"]
                .as_str()
                .is_some_and(|v| v.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)))
        );
        ensure!(private["file_limits"] == created["file_limits"]);
        ensure!(private["text"].as_str().is_some_and(|s| s.contains(&size)));
        age(&db, id, window(&private, 1)?, 5 * DAY)?;
        tick(port).await?;
        let ended = snapshot(port, &third).await?;
        ensure!(ended["groups"] == json!([]) && events(&ended, WARNING).is_empty());
        let notices = events(&ended, "group_dissolved");
        ensure!(
            notices.len() == 1
                && notices[0]["group_id"] == id
                && notices[0]["reason"] == "low_membership"
        );
        Ok(())
    }
}
