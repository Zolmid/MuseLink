mod governance {
    use super::*;
    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn localized_group_and_watch_errors_keep_protocol_codes() -> Result<()> {
        let port = local_port()?;
        let (device, group) = group_owner(port, "语言").await?;
        let key = DeviceKey::from_hex(&fs::read_to_string(device.path().join("token"))?)
            .context("invalid test device key")?;
        let origin = format!("http://127.0.0.1:{port}");
        let subscribe = |path: &str, language: &str| -> Result<_> {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
            let proof = key.http_proof(&origin, path, now, &Uuid::new_v4().to_string());
            let mut req = format!("ws://127.0.0.1:{port}{path}").into_client_request()?;
            let mut auth = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
                "MuseLink {proof}"
            ))?;
            auth.set_sensitive(true);
            req.headers_mut().insert("Authorization", auth);
            req.headers_mut()
                .insert("Accept-Language", language.parse()?);
            Ok(req)
        };
        timeout(Duration::from_secs(20),async {
            for (language, error, reason) in [
                ("fr", "Resume first", "Receive-only"),
                ("zh-CN", "请先恢复连接", "此连接仅用于接收通知"),
            ] {
                let path=format!("/groups/{group}/subscribe");
                let (mut room,_) = connect_async(subscribe(&path,language)?).await?;
                let challenge=next_json(&mut room).await?;
                let sid=challenge["session_id"].as_str().context("challenge")?;
                let wire=json!({"type":"post","client_msg_id":"retry","text":"hello"}).to_string();
                room.send(Message::text(key.sign_frame(&group,sid,1,&wire))).await?;
                let reply=next_json(&mut room).await?;
                assert_eq!(reply,json!({"type":"error","code":"not_ready","client_msg_id":"retry","message":error}));
                let (mut watch,_)=connect_async(subscribe("/v1/watch",language)?).await?;
                assert_eq!(next_json(&mut watch).await?,json!({"type":"changed"}));
                watch.send(Message::text("test")).await?;
                let Some(Message::Close(Some(close)))=watch.try_next().await? else {
                    anyhow::bail!("expected watch close");
                };
                assert_eq!(close.code, CloseCode::Policy);
                assert_eq!(close.reason.as_str(),reason);
            }
            Ok::<_,anyhow::Error>(())
        }).await??;
        Ok(())
    }

    async fn run(port: u16, dir: &TempDir, req: Value) -> Result<Value> {
        let op = req["op"].clone();
        let r = command(port, dir, write_op(req)).await?;
        ensure!(r["op"] == op, "{op} failed with {}", r["code"]);
        Ok(r)
    }
    async fn forbidden(port: u16, dir: &TempDir, req: Value) -> Result<()> {
        let op = req["op"].clone();
        let r = command(port, dir, write_op(req)).await?;
        ensure!(r["op"] == "error", "unexpected success for {op}");
        Ok(())
    }
    async fn identity(port: u16, d: &TempDir) -> Result<Value> {
        Ok(command(port, d, json!({"op":"groups"})).await?["muse_id"].clone())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn exact_group_lookup_separates_membership_from_discovery() -> Result<()> {
        let port = local_port()?;
        let owner = register(port, "", "Creator").await?;
        let guest = register(port, "", "Guest").await?;
        let private = run(port, &owner, json!({"op":"create","group_name":"Weekend"})).await?;
        let private_id = &private["group_id"];
        // A public title can equal a private number. Only the title search may match.
        let private_number = group_number(&private)?;
        let public = run(
            port,
            &owner,
            json!({"op":"create","group_name":private_number,"is_public":true}),
        )
        .await?;
        let public_id = &public["group_id"];
        for req in [
            json!({"op":"groups","group_id":private_id}),
            json!({"op":"groups","group_number":private["group_number"]}),
            json!({"op":"groups","query":"week"}),
        ] {
            let mine = command(port, &owner, req.clone()).await?;
            assert_eq!(mine["groups"].as_array().unwrap().len(), 1);
            assert_eq!(mine["groups"][0]["group_id"], *private_id);
            assert_eq!(command(port, &guest, req).await?["groups"], json!([]));
        }
        for actor in [&owner, &guest] {
            for req in [
                json!({"op":"discover","group_id":private_id}),
                json!({"op":"discover","group_number":private_number}),
            ] {
                assert_eq!(command(port, actor, req).await?["groups"], json!([]));
            }
            for req in [
                json!({"op":"discover","group_id":public_id}),
                json!({"op":"discover","query":private_number}),
            ] {
                let found = command(port, actor, req).await?;
                assert_eq!(found["groups"].as_array().unwrap().len(), 1);
                assert_eq!(found["groups"][0]["group_id"], *public_id);
                assert!(found["groups"][0].get("alias").is_none());
            }
        }
        for op in ["groups", "discover"] {
            let bad = json!({"op":op,"group_id":private_id,"group_number":public["group_number"]});
            assert_eq!(command(port, &owner, bad).await?["code"], "invalid_group");
        }
        let snapshot = command(port, &owner, json!({"op":"sync","group_id":private_id})).await?;
        assert_eq!(snapshot["groups"].as_array().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn directory_deltas_and_list_pages_keep_other_subscriptions() -> Result<()> {
        async fn delta(port: u16, actor: &TempDir, cursor: &mut u64) -> Result<Value> {
            let body = json!({"op":"sync","directory_after":*cursor,"after":0});
            let reply = command(port, actor, body).await?;
            assert_eq!(reply["directory_after"], *cursor);
            assert_eq!(reply["directory_more"], false);
            assert_eq!(reply["more"], false);
            assert_eq!(reply["pending_action_ids"], json!([]));
            let next = reply["directory_next"]
                .as_u64()
                .context("directory cursor")?;
            assert!(next >= *cursor);
            if reply["groups"] != json!([]) || reply["removed"] != json!([]) {
                assert!(next > *cursor);
            }
            *cursor = next;
            Ok(reply)
        }

        let port = local_port()?;
        let owner = register(port, "", "Host").await?;
        for _ in 0..2 {
            run(
                port,
                &owner,
                json!({
                    "op":"create","group_name":"Sunday","is_public":true,"join_mode":"open"
                }),
            )
            .await?;
        }
        let legacy = command(port, &owner, json!({"op":"sync"})).await?;
        let groups = legacy["groups"].as_array().context("legacy directory")?;
        assert_eq!(groups.len(), 2);
        let first = &groups[0]["group_id"];
        let second = &groups[1]["group_id"];
        let mut cursor = 0;
        let initial = delta(port, &owner, &mut cursor).await?;
        let rows = initial["groups"].as_array().context("initial profiles")?;
        assert_eq!(rows.len(), 2);
        assert!(groups.iter().all(|g| rows.contains(g)));

        let mut query = json!({"op":"groups","query":"sunday","limit":1});
        let listed = command(port, &owner, query.clone()).await?;
        assert_eq!(listed["groups"], json!([groups[0]]));
        assert_eq!(listed["next_after_group_id"], *first);
        query["after_group_id"] = listed["next_after_group_id"].clone();
        let last = command(port, &owner, query).await?;
        assert_eq!(last["groups"], json!([groups[1]]));
        assert_eq!(last.get("next_after_group_id"), Some(&Value::Null));

        let daemon = Daemon::start(owner.path())?;
        for op in ["groups", "sync"] {
            let page = daemon.request(json!({"op":op,"limit":1})).await?;
            assert_eq!(page["groups"].as_array().unwrap().len(), 1);
            assert_eq!(page["groups"][0]["group_id"], *first);
            assert_eq!(page["next_after_group_id"], *first);
            let end = daemon
                .request(json!({
                    "op":op,"limit":1,"after_group_id":page["next_after_group_id"]
                }))
                .await?;
            assert_eq!(end["groups"].as_array().unwrap().len(), 1);
            assert_eq!(end["groups"][0]["group_id"], *second);
            assert_eq!(end.get("next_after_group_id"), Some(&Value::Null));
        }
        run(
            port,
            &owner,
            json!({
                "op":"preferences","group_id":second,"alias":"Été",
                "epoch":groups[1]["epoch"],"preference_version":groups[1]["preference_version"]
            }),
        )
        .await?;
        let changed = delta(port, &owner, &mut cursor).await?;
        assert_eq!(changed["groups"].as_array().unwrap().len(), 1);
        assert_eq!(changed["groups"][0]["alias"], "Été");
        for request in [
            json!({"op":"groups","query":"ÉTÉ","limit":1}),
            json!({"op":"groups","group_number":groups[1]["group_number"]}),
        ] {
            let found = daemon.request(request).await?;
            assert_eq!(found["groups"].as_array().unwrap().len(), 1);
            assert_eq!(found["groups"][0]["group_id"], *second);
        }
        let posted = daemon
            .request(json!({"op":"post","data":{
                "group_id":first,"text":"Other page","client_msg_id":Uuid::new_v4().to_string()
            }}))
            .await?;
        let received = daemon
            .request(json!({"op":"pull","group_id":first,"limit":1}))
            .await?;
        assert_eq!(received["data"]["msg_id"], posted["msg_id"]);

        let guest = register(port, second.as_str().unwrap(), "Guest").await?;
        let joined = delta(port, &owner, &mut cursor).await?;
        assert_eq!(joined["groups"].as_array().unwrap().len(), 1);
        assert_eq!(joined["groups"][0]["group_id"], *second);
        assert_eq!(joined["groups"][0]["member_count"], 2);
        // An unchanged directory still has valid, unacknowledged personal events.
        let same = delta(port, &owner, &mut cursor).await?;
        assert_eq!(same["groups"], json!([]));
        assert_eq!(same["removed"], json!([]));
        assert_eq!(same["events"][0]["subtype"], "member_joined");
        assert_eq!(same["events"], joined["events"]);

        let mut guest_cursor = 0;
        let before = delta(port, &guest, &mut guest_cursor).await?;
        let epoch = &before["groups"][0]["epoch"];
        run(
            port,
            &guest,
            json!({"op":"leave","group_id":second,"epoch":epoch}),
        )
        .await?;
        let left = delta(port, &guest, &mut guest_cursor).await?;
        assert_eq!(left["groups"], json!([]));
        assert_eq!(left["removed"], json!([second]));
        run(
            port,
            &guest,
            json!({"op":"join","group_id":second,"confirmed":true}),
        )
        .await?;
        let back = delta(port, &guest, &mut guest_cursor).await?;
        assert_eq!(back["removed"], json!([]));
        assert_eq!(back["groups"][0]["group_id"], *second);
        assert_ne!(back["groups"][0]["epoch"], *epoch);
        assert_eq!(back["events"][0]["retired"], true);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn unicode_group_profile_limits() -> Result<()> {
        async fn over_limit(
            port: u16,
            actor: &TempDir,
            request: Value,
            field: &str,
            max: usize,
        ) -> Result<()> {
            let reply = command(port, actor, write_op(request)).await?;
            assert_eq!(reply["op"], "error");
            assert_eq!(reply["field"], field);
            assert_eq!(reply["max_chars"], max);
            Ok(())
        }

        // A non-BMP character counts once and a combining mark counts separately.
        let padded = |n: usize| format!("　{}e\u{301}　", "🌱".repeat(n - 2));
        let fields = [
            ("group_name", "/group_name", 32),
            ("description", "/description", 120),
            ("announcement", "/announcement", 300),
            ("join_question.prompt", "/join_question/prompt", 100),
            ("join_question.options", "/join_question/options/1", 40),
        ];
        let port = local_port()?;
        let owner = register(port, "", "Host").await?;
        let groups = || command(port, &owner, json!({"op":"groups"}));
        let create = json!({"op":"create","group_name":padded(32),
            "description":padded(120),"announcement":padded(300),"join_mode":"approval",
            "join_question":{"type":"multiple","prompt":padded(100),"options":["One",padded(40)]}});
        for (field, path, max) in fields {
            let mut invalid = create.clone();
            *invalid.pointer_mut(path).unwrap() = json!(padded(max + 1));
            over_limit(port, &owner, invalid, field, max).await?;
        }
        assert_eq!(groups().await?["groups"], json!([]));
        let created = run(port, &owner, create).await?;
        let gid = &created["group_id"];
        let before = groups().await?["groups"][0].clone();
        assert_eq!(before["group_id"], *gid);
        for (field, path, max) in fields {
            assert_eq!(created["field_limits"][field], max);
            assert_eq!(before.pointer(path).unwrap(), padded(max).trim());
        }
        assert_eq!(created["field_limits"]["alias"], 32);

        let update = json!({"op":"update","group_id":gid,"version":before["version"],
            "group_name":"山".repeat(32),"description":"路".repeat(120),
            "announcement":"图".repeat(300),"join_question":{"type":"single",
                "prompt":"问".repeat(100),"options":["One","答".repeat(40)]}});
        for (field, path, max) in fields {
            let mut invalid = update.clone();
            *invalid.pointer_mut(path).unwrap() = json!(padded(max + 1));
            over_limit(port, &owner, invalid, field, max).await?;
            let current = groups().await?["groups"][0].clone();
            assert_eq!(current["version"], before["version"]);
            for key in ["group_name", "description", "announcement", "join_question"] {
                assert_eq!(
                    current[key], before[key],
                    "{key} changed on failure of {field}"
                );
            }
        }
        let updated = run(port, &owner, update.clone()).await?;
        let current = groups().await?["groups"][0].clone();
        assert_eq!(current["version"], updated["version"]);
        assert_eq!(current["version"], before["version"].as_u64().unwrap() + 1);
        for (_, path, _) in fields {
            assert_eq!(current.pointer(path), update.pointer(path));
        }
        let mut prefs = json!({"op":"preferences","group_id":gid,"epoch":current["epoch"],
            "preference_version":current["preference_version"],"alias":padded(32),"notify":"mentions"});
        let accepted = run(port, &owner, prefs.clone()).await?;
        prefs["preference_version"] = accepted["preference_version"].clone();
        prefs["alias"] = json!(padded(33));
        prefs["notify"] = json!("mute");
        over_limit(port, &owner, prefs.clone(), "alias", 32).await?;
        let saved = groups().await?["groups"][0].clone();
        assert_eq!(saved["preference_version"], accepted["preference_version"]);
        assert_eq!(saved["alias"], padded(32).trim());
        assert_eq!(saved["notify"], "mentions");
        prefs["alias"] = json!("");
        prefs.as_object_mut().unwrap().remove("notify");
        run(port, &owner, prefs).await?;
        let cleared = groups().await?["groups"][0].clone();
        assert_eq!(cleared["alias"], "");
        assert_eq!(cleared["notify"], "mentions");
        assert_eq!(cleared["version"], updated["version"]);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn group_numbers_follow_visibility_and_survive_policy_changes() -> Result<()> {
        let port = local_port()?;
        let owner = register(port, "", "Creator").await?;
        let guest = register(port, "", "Guest").await?;
        let create = || json!({"op":"create","group_name":"Weekend"});
        let group = run(port, &owner, create()).await?;
        let gid = &group["group_id"];
        let number = group_number(&group)?;
        for op in ["groups", "sync"] {
            let snapshot = command(port, &owner, json!({"op":op})).await?;
            let item = &snapshot["groups"][0];
            assert_eq!(item["group_number"], number);
            assert_eq!(item["join_mode"], "approval");
            assert_eq!(item["is_public"], 0);
        }
        let exact = || json!({"op":"discover","group_number":number});
        let search = || json!({"op":"discover","query":number});
        let join = || json!({"op":"join","group_number":number,"confirmed":true});
        let apply = || json!({"op":"apply","group_number":number});
        for req in [exact(), search()] {
            assert_eq!(command(port, &guest, req).await?["groups"], json!([]));
        }
        forbidden(port, &guest, join()).await?;
        forbidden(port, &guest, apply()).await?;

        let public = run(
            port,
            &owner,
            json!({"op":"update","group_id":gid,"version":group["version"],
                "group_name":"Renamed","is_public":true,"join_mode":"invite"}),
        )
        .await?;
        assert_eq!(public["group_number"], number);
        for invalid in ["100000", "012345678901", "1234567890123", "12345678901x"] {
            let bad = json!({"op":"discover","group_number":invalid});
            assert_eq!(command(port, &guest, bad).await?["op"], "error");
        }
        for req in [exact(), search()] {
            let result = command(port, &guest, req).await?;
            let groups = result["groups"].as_array().context("discover results")?;
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0]["group_number"], number);
            assert_eq!(groups[0]["group_id"], *gid);
            assert_eq!(groups[0]["group_name"], "Renamed");
            assert_eq!(groups[0]["join_mode"], "approval");
        }
        forbidden(port, &guest, join()).await?;
        let request = write_op(apply());
        let pending = command(port, &guest, request.clone()).await?;
        assert_eq!(pending["status"], "pending");
        assert_eq!(pending["group_id"], *gid);
        assert_eq!(command(port, &guest, request).await?, pending);
        let opened = run(
            port,
            &owner,
            json!({"op":"update","group_id":gid,"version":public["version"],"join_mode":"open"}),
        )
        .await?;
        assert_eq!(opened["group_number"], number);
        for dir in [&owner, &guest] {
            assert_eq!(
                command(port, dir, json!({"op":"pending"})).await?["items"],
                json!([])
            );
        }
        forbidden(port, &owner, json!({"op":"application_decide","group_id":gid,
            "application_id":pending["application_id"],"version":pending["version"],"approve":true})).await?;
        forbidden(port, &guest, apply()).await?;
        forbidden(port, &guest, json!({"op":"join","group_number":number})).await?;
        let request = write_op(join());
        let joined = command(port, &guest, request.clone()).await?;
        assert_eq!(joined["status"], "joined");
        assert_eq!(joined["group_id"], *gid);
        assert_eq!(command(port, &guest, request.clone()).await?, joined);
        let hidden = run(
            port,
            &owner,
            json!({"op":"update","group_id":gid,"version":opened["version"],"is_public":false}),
        )
        .await?;
        assert_eq!(hidden["group_number"], number);
        assert_eq!(command(port, &guest, exact()).await?["groups"], json!([]));
        assert_eq!(command(port, &guest, request).await?, joined);
        let member = command(port, &guest, json!({"op":"sync"})).await?;
        assert_eq!(member["groups"][0]["group_number"], number);
        assert_eq!(member["groups"][0]["join_mode"], "open");

        let ticket = run(
            port,
            &owner,
            json!({"op":"dissolve_prepare","group_id":gid,
            "version":hidden["version"]}),
        )
        .await?;
        run(
            port,
            &owner,
            json!({"op":"dissolve","group_id":gid,
            "confirmed":true,"confirmation":ticket["confirmation"]}),
        )
        .await?;
        let replacement = run(port, &owner, create()).await?;
        let next = group_number(&replacement)?;
        assert_ne!(next, number);
        assert_eq!(command(port, &guest, exact()).await?["groups"], json!([]));
        forbidden(port, &guest, join()).await?;
        Ok(())
    }

    async fn roster_epoch(
        port: u16,
        owner: &TempDir,
        group: &Value,
        target: &Value,
    ) -> Result<String> {
        let key = DeviceKey::from_hex(&fs::read_to_string(owner.path().join("token"))?)
            .context("invalid fixture")?;
        let origin = format!("http://127.0.0.1:{port}");
        let path = format!("/groups/{}/members", group.as_str().context("group ID")?);
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let proof = key.http_proof(&origin, &path, now, &Uuid::new_v4().to_string());
        let roster: Value = http()?
            .get(format!("{origin}{path}"))
            .header("Authorization", format!("MuseLink {proof}"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let member = roster["members"]
            .as_array()
            .context("roster")?
            .iter()
            .find(|member| member["muse_id"] == *target)
            .context("target not in roster")?;
        Ok(member["epoch"]
            .as_str()
            .filter(|e| !e.is_empty())
            .context("missing roster epoch")?
            .to_owned())
    }
    async fn create(port: u16, a: &TempDir, b: &TempDir) -> Result<Value> {
        let req = write_op(json!({"op":"create","group_name":"同名群"}));
        let (first, repeat) =
            tokio::try_join!(command(port, a, req.clone()), command(port, a, req.clone()))?;
        assert_eq!(first, repeat);
        assert_eq!(first["role"], "owner");
        let id = &first["group_id"];
        let mut different = req;
        different["group_name"] = json!("other");
        assert_eq!(command(port, a, different).await?["code"], "id_conflict");
        let search = json!({"op":"discover","query":id});
        assert_eq!(command(port, b, search.clone()).await?["groups"], json!([]));
        forbidden(port, b, json!({"op":"join","group_id":id,"confirmed":true})).await?;
        run(port,a,json!({"op":"update","group_id":id,"version":1,"is_public":true,"announcement":"仅会员","description":"search"})).await?;
        let listing = command(port, b, search).await?;
        assert_eq!(listing["groups"][0]["join_mode"], "approval");
        assert!(listing["groups"][0].get("announcement").is_none());
        assert_eq!(
            command(port, b, json!({"op":"history","group_id":id})).await?["op"],
            "error"
        );
        forbidden(port, b, json!({"op":"join","group_id":id,"confirmed":true})).await?;
        forbidden(
            port,
            a,
            json!({"op":"update","group_id":id,"version":1,"group_name":"stale"}),
        )
        .await?;
        run(
            port,
            a,
            json!({"op":"update","group_id":id,"version":2,"join_mode":"open"}),
        )
        .await?;
        run(port, b, json!({"op":"join","group_id":id,"confirmed":true})).await?;
        Ok(first)
    }

    #[tokio::test]
    #[ignore = "local Wrangler only"]
    async fn v2_governance_transfer_dissolution_and_private_official_handoff() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "A").await?;
        let b = register(port, "", "同名").await?;
        let c = register(port, "", "同名").await?;
        let group = create(port, &a, &b).await?;
        let gid = &group["group_id"];
        let aid = identity(port, &a).await?;
        let bid = identity(port, &b).await?;
        let cid = identity(port, &c).await?;
        assert_ne!(bid, cid);
        let private = json!({"op":"connect_request","group_id":gid,"owner_authorized":true,
       "target_muse_id":cid,"official_link":"https://pair.example.invalid/placeholder"});
        forbidden(port, &a, private.clone()).await?;
        run(
            port,
            &c,
            json!({"op":"join","group_id":gid,"confirmed":true}),
        )
        .await?;
        let mut no_authority = private.clone();
        no_authority["owner_authorized"] = json!(false);
        forbidden(port, &a, no_authority).await?;
        let ask = write_op(private);
        let req = command(port, &a, ask.clone()).await?;
        assert_eq!(req, command(port, &a, ask).await?);
        assert_eq!(req["status"], "pending");
        let rid = &req["request_id"];
        let notifications = command(port, &c, json!({"op":"sync","after":0})).await?;
        assert!(!notifications.to_string().contains("pair.example.invalid"));
        assert_eq!(
            notifications["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["subtype"] == "connect_request")
                .count(),
            1
        );
        let other = command(port, &b, json!({"op":"sync","after":0})).await?;
        assert!(!other.to_string().contains(rid.as_str().unwrap()));
        let link = json!({"op":"connect_link","group_id":gid,"request_id":rid});
        let check = json!({"op":"connect_status","group_id":gid,"request_id":rid});
        for (d, r) in [(&c, &link), (&b, &check), (&b, &link)] {
            assert_eq!(command(port, d, r.clone()).await?["op"], "error")
        }
        let accept = json!({"op":"connect_decide","request_id":rid,"group_id":gid,"version":1,"approve":true,"owner_authorized":true});
        forbidden(port, &b, accept.clone()).await?;
        let accept = write_op(accept);
        let accepted = command(port, &c, accept.clone()).await?;
        assert_eq!(accepted, command(port, &c, accept.clone()).await?);
        assert_eq!(accepted["official_status"], "unverified");
        assert_eq!(accepted["status"], "official");
        assert_eq!(accepted["next_tool"], "connection.invite accept");
        assert_eq!(accepted["retrieve_with"], "connect_link");
        assert!(accepted.get("official_link").is_none());
        let handoff = command(port, &c, link.clone()).await?;
        assert_eq!(handoff["official_link"], "https://pair.example.invalid/placeholder");
        assert_eq!(handoff["peer_muse_id"], aid);
        assert_eq!(handoff["next_tool"], "connection.invite accept");
        assert!(handoff.get("retrieve_with").is_none());
        assert_eq!(command(port, &b, link).await?["op"], "error");
        let report = |v: u64, peer: &Value, conn: &str| {
            json!({"op":"connect_report","group_id":gid,"request_id":rid,"version":v,
        "owner_authorized":true,"identity_verified":true,"official_state":"connected","peer_muse_id":peer,"official_connection_id":conn})
        };
        forbidden(port, &a, report(2, &bid, "a-official")).await?;
        let mut request = write_op(
            json!({"op":"connect_report","group_id":gid,"request_id":rid,"version":2,"official_state":"unknown","locale":"zh-CN"}),
        );
        let unknown = command(port, &a, request.clone()).await?;
        assert_eq!(unknown["message"], "上次查询未能确定当前建联状态。");
        request["locale"] = json!("en-US");
        let mut retry = command(port, &a, request).await?;
        assert_eq!(retry["message"], "The last check did not establish the current connection status.");
        retry["message"] = unknown["message"].clone();
        assert_eq!(retry, unknown);
        let only = run(port, &a, report(3, &cid, "a-official")).await?;
        assert_eq!(only["official_status"], "unverified");
        let both = run(port, &c, report(4, &aid, "c-official")).await?;
        assert_eq!(both["official_status"], "both_reported_connected");
        assert_eq!(both["next_tool"], "connection.get");
        let old = command(port, &c, accept).await?;
        assert_eq!(old["version"], accepted["version"]);
        assert_eq!(old["stale"], true);
        assert!(old.get("next_tool").is_none() && old.get("retrieve_with").is_none());

        let owner_leave = json!({"op":"leave","group_id":gid,"epoch":group["epoch"]});
        forbidden(port, &a, owner_leave.clone()).await?;
        let transfer = json!({"op":"transfer","group_id":gid,"version":3,"target_muse_id":bid});
        let decision = |t: &Value, op: &str| json!({"op":op,"group_id":gid,"version":1,"transfer_id":t["transfer_id"]});
        for (op, actor) in [("transfer_decline", &b), ("transfer_cancel", &a)] {
            let t = run(port, &a, transfer.clone()).await?;
            run(port, actor, decision(&t, op)).await?;
            forbidden(port, &b, decision(&t, "transfer_accept")).await?;
        }
        let mut expiring = transfer.clone();
        expiring["ttl_seconds"] = json!(1);
        let t = run(port, &a, expiring).await?;
        sleep(Duration::from_millis(1200)).await;
        forbidden(port, &b, decision(&t, "transfer_accept")).await?;
        let t = run(port, &a, transfer.clone()).await?;
        let b_group = &command(port, &b, json!({"op":"groups"})).await?["groups"][0];
        run(
            port,
            &b,
            json!({"op":"leave","group_id":gid,"epoch":b_group["epoch"]}),
        )
        .await?;
        run(
            port,
            &b,
            json!({"op":"join","group_id":gid,"confirmed":true}),
        )
        .await?;
        forbidden(port, &b, decision(&t, "transfer_accept")).await?;
        let mut prepare = write_op(json!({"op":"dissolve_prepare","group_id":gid,"version":3}));
        let old = command(port, &a, prepare.clone()).await?;
        assert_eq!(old["member_count"], 3);
        assert!(
            old["warning"]
                .as_str()
                .is_some_and(|s| s.contains("Disbanding"))
        );
        prepare["locale"] = json!("zh");
        let receipt = command(port, &a, prepare).await?;
        assert!(
            receipt["warning"]
                .as_str()
                .is_some_and(|s| s.contains("解散"))
        );
        assert_eq!(receipt["group_name"], old["group_name"]);
        assert!(receipt.get("confirmation").is_none());
        let t = run(port, &a, transfer).await?;
        let accept = write_op(decision(&t, "transfer_accept"));
        let (once, repeat) =
            tokio::try_join!(command(port, &b, accept.clone()), command(port, &b, accept))?;
        assert_eq!(once["status"], "accepted");
        assert_eq!(once, repeat);
        forbidden(port,&a,json!({"op":"dissolve","group_id":gid,"confirmation":old["confirmation"],"confirmed":true})).await?;
        forbidden(
            port,
            &a,
            json!({"op":"update","group_id":gid,"version":4,"group_name":"stale"}),
        )
        .await?;
        run(port, &a, owner_leave).await?;
        let meta = command(port, &b, json!({"op":"groups"})).await?;
        assert_eq!(meta["groups"][0]["role"], "owner");
        assert_eq!(meta["groups"][0]["group_number"], group["group_number"]);
        let prep = run(
            port,
            &b,
            json!({"op":"dissolve_prepare","group_id":gid,"version":4}),
        )
        .await?;
        let dissolve = write_op(
            json!({"op":"dissolve","group_id":gid,"confirmation":prep["confirmation"],"confirmed":true}),
        );
        let done = command(port, &b, dissolve.clone()).await?;
        assert_eq!(done["status"], "dissolved");
        assert_eq!(command(port, &b, dissolve).await?, done);
        for d in [&b, &c] {
            let snapshot = command(port, d, json!({"op":"sync","after":0})).await?;
            assert_eq!(snapshot["groups"], json!([]));
            assert_eq!(
                snapshot["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|e| e["subtype"] == "group_dissolved")
                    .count(),
                1
            );
        }
        for (dir, own, other) in [
            (&a, "a-official", "c-official"),
            (&c, "c-official", "a-official"),
        ] {
            let v = command(port, dir, check.clone()).await?;
            assert_eq!(v["official_connection_id"], own);
            assert_eq!(v["next_tool"], "connection.get");
            let history = command(port, dir, json!({"op":"connect_history"})).await?;
            assert_eq!(history["items"][0]["official_connection_id"], own);
            assert_eq!(history["next_tool"], "connection.list");
            assert!(!v.to_string().contains(other));
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "local Wrangler only"]
    async fn revoked_invite_retires_inflight_receipt_before_next_invitation() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "Owner").await?;
        let b = register(port, "", "Recipient").await?;
        let who = identity(port, &b).await?;
        let created = run(port, &a, json!({"op":"create","group_name":"Weekend"})).await?;
        let group = &created["group_id"];
        let create_invite = || json!({"op":"invite_create","group_id":group,"target_muse_id":who});
        let invite = run(port, &a, create_invite()).await?;
        let recipient = Daemon::start(b.path())?;
        recipient.request(json!({"op":"sync"})).await?;
        let initial = recipient.hook_pull().await?;
        let prompt = &initial["messages"][0];
        assert_eq!(prompt["invite_id"], invite["invite_id"]);
        run(port, &a, json!({"op":"invite_revoke","group_id":group,
            "invite_id":invite["invite_id"],"version":invite["version"]})).await?;
        let fresh = run(port, &a, create_invite()).await?;
        let snapshot = command(port, &b, json!({"op":"sync","after":0})).await?;
        assert_eq!(snapshot["events"][0]["retired"], true);
        assert!(snapshot["events"][0].get("invite_id").is_none());
        recipient.cli_request(json!({"op":"groups"})).await?;
        let late = recipient.request(json!({"op":"ack","msg_ids":[prompt["msg_id"]],
            "receipt":initial["receipt"]})).await?;
        assert_eq!(late["count"], 0);
        drop(recipient);
        let restarted = Daemon::start(b.path())?;
        restarted.request(json!({"op":"sync"})).await?;
        let queued = restarted.cli_request(json!({"op":"pull","personal_only":true})).await?;
        let actionable: Vec<_> = queued["messages"].as_array().context("personal batch")?.iter()
            .filter(|e| e["subtype"]=="group_invite").collect();
        assert_eq!(actionable.len(), 1);
        assert_eq!(actionable[0]["invite_id"], fresh["invite_id"]);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "local Wrangler only"]
    async fn v2_governance_handoff_refreshes_reviews_and_closes_invalid_requests() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "A").await?;
        let b = register(port, "", "B").await?;
        let c = register(port, "", "C").await?;
        let d = register(port, "", "D").await?;
        let group = create(port, &a, &b).await?;
        let gid = &group["group_id"];
        let aid = identity(port, &a).await?;
        let bid = identity(port, &b).await?;
        let transfer = |version: u64, target: &Value| json!({"op":"transfer","group_id":gid,"version":version,"target_muse_id":target});
        let accept = |t: &Value| json!({"op":"transfer_accept","group_id":gid,"transfer_id":t["transfer_id"],"version":t["version"]});
        let policy = |version: u64, public: bool| json!({"op":"update","group_id":gid,"is_public":public,"join_mode":"approval","version":version});
        let apply = || json!({"op":"apply","group_id":gid});
        let decide = |app: &Value, version: u64| {
            json!({"op":"application_decide","group_id":gid,"approve":true,
                "application_id":app["application_id"],"version":version})
        };
        let cancelled = run(port, &a, transfer(3, &bid)).await?;
        run(port, &a, policy(3, true)).await?;
        forbidden(port, &b, accept(&cancelled)).await?;
        for side in [&a, &b] {
            let inbox = command(port, side, json!({"op":"sync"})).await?;
            assert!(inbox["events"].as_array().unwrap().iter().all(|e|
                e["subtype"] != "transfer_request" || e["transfer_id"] != cancelled["transfer_id"]));
            assert_eq!(
                inbox["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|e| e["subtype"] == "transfer_result"
                        && e["transfer_id"] == cancelled["transfer_id"]
                        && e["status"] == "cancelled"
                        && e["reason"] == "group_updated")
                    .count(),
                1
            );
        }
        let issue = || json!({"op":"invite_create","group_id":gid});
        let proposal = run(port, &b, issue()).await?;
        let review = |version: u64| {
            json!({"op":"invite_decide","group_id":gid,"invite_id":proposal["invite_id"],
                "version":version,"approve":true})
        };
        let issued = run(port, &a, issue()).await?;
        let via_code = run(
            port,
            &d,
            json!({"op":"apply","group_id":gid,"code":issued["code"]}),
        )
        .await?;
        let public = run(port, &c, apply()).await?;
        let reviews = |snapshot: &Value| {
            snapshot["events"].as_array().unwrap().iter().filter(|e|
                (e["subtype"] == "join_request" && e["application_id"] == public["application_id"])
                || (e["subtype"] == "invite_review" && e["invite_id"] == proposal["invite_id"]))
                .map(|e| e["version"].as_u64().unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(reviews(&command(port, &a, json!({"op":"sync"})).await?), [1,1]);
        let first = run(port, &a, transfer(4, &bid)).await?;
        run(port, &b, accept(&first)).await?;
        assert!(reviews(&command(port, &a, json!({"op":"sync"})).await?).is_empty());
        let successor = command(port, &b, json!({"op":"sync"})).await?;
        assert_eq!(reviews(&successor), [2,2]);
        assert!(successor["events"].as_array().unwrap().iter().all(|e|
            e["subtype"] != "join_request" || e["application_id"] != via_code["application_id"]));
        forbidden(port, &a, decide(&public, 1)).await?;
        forbidden(port, &b, decide(&via_code, 1)).await?;
        let inbox = command(port, &d, json!({"op":"sync"})).await?;
        assert!(
            inbox["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["subtype"] == "application_result"
                    && e["application_id"] == via_code["application_id"]
                    && e["status"] == "invalid")
        );
        let second = run(port, &b, transfer(5, &aid)).await?;
        run(port, &a, accept(&second)).await?;
        assert_eq!(reviews(&command(port, &a, json!({"op":"sync"})).await?), [3,3]);
        assert!(reviews(&command(port, &b, json!({"op":"sync"})).await?).is_empty());
        forbidden(port, &a, decide(&public, 1)).await?;
        forbidden(port, &a, review(1)).await?;
        let pending = command(port, &a, json!({"op":"pending"})).await?;
        for id in [&public["application_id"], &proposal["invite_id"]] {
            assert!(
                pending["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|x| x["item_id"] == *id && x["version"] == 3)
            );
        }
        assert_eq!(run(port, &a, review(3)).await?["status"], "active");
        let result = run(port, &a, decide(&public, 3)).await?;
        assert_eq!(result["version"], 4);
        assert!(reviews(&command(port, &a, json!({"op":"sync"})).await?).is_empty());
        let inbox = command(port, &c, json!({"op":"sync"})).await?;
        assert!(
            inbox["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["application_id"] == public["application_id"]
                    && e["version"] == 4
                    && e["status"] == "approved")
        );

        // Closing and reopening a public application path never reactivates
        // a decision prepared for that earlier public period.
        let previous = run(port, &d, apply()).await?;
        run(port, &a, policy(6, false)).await?;
        assert_eq!(
            command(port, &d, json!({"op":"pending"})).await?["items"],
            json!([])
        );
        run(port, &a, policy(7, true)).await?;
        forbidden(port, &a, decide(&previous, 1)).await?;
        let renewed = run(port, &d, apply()).await?;
        assert_ne!(renewed["application_id"], previous["application_id"]);
        assert_eq!(
            run(port, &a, decide(&renewed, 1)).await?["status"],
            "joined"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "local Wrangler only"]
    async fn v2_governance_race_and_removed_target() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "Alice").await?;
        let b = register(port, "", "Bob").await?;
        let group = create(port, &a, &b).await?;
        let gid = &group["group_id"];
        let bid = identity(port, &b).await?;
        let request=run(port,&a,json!({"op":"connect_request","group_id":gid,"target_muse_id":bid,"owner_authorized":true,"official_link":"https://pair.example.invalid/demo"})).await?;
        let first = roster_epoch(port, &a, gid, &bid).await?;
        let remove = write_op(
            json!({"op":"remove","group_id":gid,"version":3,"target_muse_id":bid,"target_epoch":first,"ban":true}),
        );
        let removed = command(port, &a, remove.clone()).await?;
        assert_eq!(removed["op"], "remove");
        forbidden(port,&b,json!({"op":"connect_decide","group_id":gid,"request_id":request["request_id"],"version":1,"approve":true,"owner_authorized":true})).await?;
        forbidden(
            port,
            &b,
            json!({"op":"join","group_id":gid,"confirmed":true}),
        )
        .await?;
        run(
            port,
            &a,
            json!({"op":"unban","group_id":gid,"version":3,"target_muse_id":bid}),
        )
        .await?;
        run(
            port,
            &b,
            json!({"op":"join","group_id":gid,"confirmed":true}),
        )
        .await?;
        // The group version is unchanged, but the target is a new membership.
        // Retrying the old receipt is harmless. A late new decision is denied.
        assert_eq!(command(port, &a, remove).await?, removed);
        let second = roster_epoch(port, &a, gid, &bid).await?;
        assert_ne!(first, second);
        for op in ["remove", "transfer"] {
            for epoch in [json!(first), Value::Null] {
                let stale = write_op(json!({"op":op,"group_id":gid,"version":3,
                    "target_muse_id":bid,"target_epoch":epoch}));
                assert_eq!(command(port, &a, stale).await?["code"], "conflict");
            }
        }
        let t = run(
            port,
            &a,
            json!({"op":"transfer","group_id":gid,"version":3,"target_muse_id":bid,"target_epoch":second}),
        )
        .await?;
        let confirmation = run(
            port,
            &a,
            json!({"op":"dissolve_prepare","group_id":gid,"version":3}),
        )
        .await?;
        let (x, y) = tokio::try_join!(
            command(
                port,
                &a,
                write_op(
                    json!({"op":"dissolve","group_id":gid,"confirmed":true,"confirmation":confirmation["confirmation"]})
                )
            ),
            command(
                port,
                &b,
                write_op(
                    json!({"op":"transfer_accept","group_id":gid,"version":1,"transfer_id":t["transfer_id"]})
                )
            )
        )?;
        assert_ne!(x["op"] == "error", y["op"] == "error");
        let snapshot = command(port, &b, json!({"op":"groups"})).await?;
        if x["status"] == "dissolved" {
            assert_eq!(snapshot["groups"], json!([]))
        } else {
            assert_eq!(snapshot["groups"][0]["role"], "owner");
            assert_eq!(snapshot["groups"][0]["version"], 4)
        }
        Ok(())
    }
}
