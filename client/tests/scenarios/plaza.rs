mod plaza {
    use super::*;

    struct Feed<'a> {
        number: &'a str,
        url: String,
        socket: Socket,
    }

    impl<'a> Feed<'a> {
        async fn open(port: u16, number: &'a str, expected: &Value) -> Result<Self> {
            // Put this group first even when other scenarios have filled a page.
            let previous = number.parse::<u64>()? - 1;
            let query = if previous >= 100_000_000_000 {
                format!("?after={previous}")
            } else {
                String::new()
            };
            let origin = format!("http://127.0.0.1:{port}");
            let mut request =
                format!("ws://127.0.0.1:{port}/v1/plaza/live{query}").into_client_request()?;
            request.headers_mut().insert("Origin", origin.parse()?);
            let (mut socket, _) = connect_async(request).await?;
            let initial = timeout(Duration::from_secs(8), next_json(&mut socket)).await??;
            let feed = Self {
                number,
                url: format!("{origin}/v1/plaza{query}"),
                socket,
            };
            assert_eq!(feed.row(&initial)?, *expected);
            feed.check_http(expected).await?;
            Ok(feed)
        }

        fn row(&self, snapshot: &Value) -> Result<Value> {
            let groups = snapshot["groups"]
                .as_array()
                .context("missing plaza groups")?;
            ensure!(groups.len() <= 24 && snapshot.get("next_after").is_some());
            let mut matches = groups.iter().filter(|g| g["group_number"] == self.number);
            let row = matches.next().cloned().unwrap_or(Value::Null);
            ensure!(matches.next().is_none(), "duplicate plaza entry");
            Ok(row)
        }

        async fn check_http(&self, expected: &Value) -> Result<()> {
            let response = http()?.get(&self.url).send().await?.error_for_status()?;
            assert_eq!(self.row(&response.json().await?)?, *expected);
            Ok(())
        }

        async fn changed(&mut self, expected: &Value) -> Result<()> {
            // A change must arrive before the periodic snapshot, without any HTTP request.
            timeout(Duration::from_secs(12), async {
                loop {
                    let event = next_json(&mut self.socket).await?;
                    if self.row(&event)? == *expected {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await
            .with_context(|| format!("plaza did not push {expected}"))??;
            self.check_http(expected).await
        }
    }

    async fn post(d: &Daemon, group: &Value) -> Result<()> {
        let sent = d
            .request(json!({"op":"post","data":{
                "group_id":group,"client_msg_id":Uuid::new_v4().to_string(),"text":"Hello"
            }}))
            .await?;
        ensure!(sent["msg_id"].is_string(), "message not accepted");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Plaza"]
    async fn create_lists_group_in_the_original_commit() -> Result<()> {
        let port = local_port()?;
        let owner = register(port, "", "Planner").await?;
        let mut request = json!({
            "op":"create", "group_name":"Night sky", "description":"Stargazing",
            "announcement":"Saturday", "is_public":true, "join_mode":"open",
            "plaza_listed":true
        });
        for (key, value, code) in [
            ("is_public", json!(false), "plaza_ineligible"),
            ("join_mode", json!("approval"), "plaza_ineligible"),
            ("plaza_listed", json!(1), "invalid_settings"),
            ("owner_authorized", json!(false), "confirmation_required"),
        ] {
            let mut invalid = request.clone();
            invalid[key] = value;
            assert_eq!(
                command(port, &owner, write_op(invalid)).await?["code"],
                code
            );
        }
        assert_eq!(
            command(port, &owner, json!({"op":"groups"})).await?["groups"],
            json!([])
        );
        let mut declined = request.clone();
        declined["plaza_listed"] = json!(false);
        let hidden = command(port, &owner, write_op(declined)).await?;
        assert_eq!(hidden["plaza_listed"], false);
        assert!(hidden.get("plaza_offer").is_none());
        let mut feed = Feed::open(port, group_number(&hidden)?, &Value::Null).await?;
        feed.socket.close(None).await?;

        request["owner_authorized"] = json!(true);
        let create = write_op(request);
        let created = command(port, &owner, create.clone()).await?;
        assert_eq!(created["version"], 1);
        assert_eq!(created["plaza_listed"], true);
        assert!(created.get("plaza_offer").is_none());
        let id = &created["group_id"];
        let number = group_number(&created)?;
        let public = json!({"group_number":number,"group_name":"Night sky",
            "description":"Stargazing","member_count":1,"active_count":0});
        let mut feed = Feed::open(port, number, &public).await?;
        let lookup = command(port, &owner, json!({"op":"groups","group_id":id})).await?;
        let profile = &lookup["groups"][0];
        assert_eq!(profile["version"], 1);
        assert_eq!(profile["announcement"], "Saturday");
        assert_eq!(profile["plaza_listed"], true);
        let unlist = json!({"op":"plaza_set","group_id":id,"listed":false});
        assert_eq!(
            command(port, &owner, write_op(unlist.clone())).await?["code"],
            "conflict"
        );
        let mut unlist = unlist;
        unlist["version"] = json!(1);
        assert_eq!(command(port, &owner, write_op(unlist)).await?["version"], 2);
        feed.changed(&Value::Null).await?;
        assert_eq!(command(port, &owner, create).await?, created);
        feed.check_http(&Value::Null).await?;
        feed.socket.close(None).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1, Room and Plaza"]
    async fn plaza_owner_listing_and_live_updates() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "Creator").await?;
        let b = register(port, "", "Member").await?;
        let mut create = write_op(json!({"op":"create","locale":"en","group_name":"Studio",
            "is_public":true,"join_mode":"open"}));
        let created = command(port, &a, create.clone()).await?;
        let id = &created["group_id"];
        let number = group_number(&created)?;
        assert_eq!(created["plaza_eligible"], true);
        assert_eq!(created["plaza_listed"], false);
        assert_eq!(
            created["plaza_offer"],
            json!({
                "op":"plaza_set","listed":true,"requires_owner_authorization":true
            })
        );
        ensure!(
            created["text"]
                .as_str()
                .is_some_and(|s| s.contains("Group Plaza") && s.contains("owner"))
        );
        create["locale"] = json!("zh-CN");
        let translated = command(port, &a, create).await?;
        assert_eq!(translated["group_number"], number);
        ensure!(
            translated["text"]
                .as_str()
                .is_some_and(|s| s.contains("群聊广场") && s.contains("主人"))
        );

        let mut feed = Feed::open(port, number, &Value::Null).await?;
        let list = |v: &Value| {
            json!({"op":"plaza_set","group_id":id,"version":v,
            "listed":true,"owner_authorized":true})
        };
        let unlist = |v: &Value| json!({"op":"plaza_set","group_id":id,"version":v,"listed":false});
        let mut undecided = list(&created["version"]);
        undecided
            .as_object_mut()
            .unwrap()
            .remove("owner_authorized");
        assert_eq!(
            command(port, &a, write_op(undecided)).await?["code"],
            "confirmation_required"
        );
        feed.check_http(&Value::Null).await?;
        let mut matrix = WriteMatrix {
            port,
            covered: Default::default(),
        };
        let listed = matrix.verify(&a, list(&created["version"])).await?;
        assert_eq!(listed["version"], 2);
        assert_eq!(listed["plaza_listed"], true);
        let mut public = json!({"group_number":number,"group_name":"Studio","description":"",
            "member_count":1,"active_count":0});
        feed.changed(&public).await?;
        let mut second = Feed::open(port, number, &public).await?;
        second.socket.close(None).await?;
        assert_eq!(
            command(port, &a, write_op(unlist(&created["version"]))).await?["code"],
            "conflict"
        );
        let same = command(port, &a, write_op(list(&listed["version"]))).await?;
        assert_eq!(same, listed);

        let owner = Daemon::start(a.path())?;
        let member = Daemon::start(b.path())?;
        let join = || write_op(json!({"op":"join","group_number":number,"confirmed":true}));
        let joined = member.request(join()).await?;
        assert_eq!(joined["status"], "joined");
        public["member_count"] = json!(2);
        feed.changed(&public).await?;
        assert_eq!(
            command(port, &b, write_op(unlist(&listed["version"]))).await?["code"],
            "forbidden"
        );
        for op in ["groups", "sync"] {
            let snapshot = member.request(json!({"op":op})).await?;
            let item = &snapshot["groups"][0];
            assert_eq!(item["group_number"], number);
            assert_eq!(item["plaza_eligible"], true);
            assert_eq!(item["plaza_listed"], true);
        }

        let changed = owner
            .request(write_op(json!({"op":"update","group_id":id,
            "version":listed["version"],"group_name":"Open studio","description":"Sketches"})))
            .await?;
        assert!(changed.get("plaza_offer").is_none());
        assert_eq!(changed["plaza_listed"], true);
        public["group_name"] = json!("Open studio");
        public["description"] = json!("Sketches");
        feed.changed(&public).await?;
        post(&owner, id).await?;
        public["active_count"] = json!(1);
        feed.changed(&public).await?;
        post(&owner, id).await?;
        feed.check_http(&public).await?;
        post(&member, id).await?;
        public["active_count"] = json!(2);
        feed.changed(&public).await?;
        let epoch = member.request(json!({"op":"groups"})).await?["groups"][0]["epoch"].clone();
        member
            .request(write_op(json!({"op":"leave","group_id":id,"epoch":epoch})))
            .await?;
        public["member_count"] = json!(1);
        public["active_count"] = json!(1);
        feed.changed(&public).await?;
        member.request(join()).await?;
        public["member_count"] = json!(2);
        feed.changed(&public).await?;

        let hidden = owner.mcp_receipt(unlist(&changed["version"])).await?;
        assert_eq!(hidden["plaza_listed"], false);
        feed.changed(&Value::Null).await?;
        let relisted = owner.mcp_receipt(list(&hidden["version"])).await?;
        feed.changed(&public).await?;
        let review = owner
            .request(write_op(json!({"op":"update","group_id":id,
            "version":relisted["version"],"join_mode":"approval"})))
            .await?;
        assert_eq!(review["plaza_eligible"], false);
        assert_eq!(review["plaza_listed"], false);
        feed.changed(&Value::Null).await?;
        assert_eq!(
            command(port, &a, write_op(list(&review["version"]))).await?["code"],
            "plaza_ineligible"
        );
        let reopened = owner
            .request(write_op(
                json!({"op":"update","group_id":id,"locale":"zh-CN",
            "version":review["version"],"join_mode":"open"}),
            ))
            .await?;
        assert_eq!(reopened["plaza_offer"], created["plaza_offer"]);
        ensure!(
            reopened["text"]
                .as_str()
                .is_some_and(|s| s.contains("群聊广场"))
        );
        assert_eq!(reopened["plaza_listed"], false);
        feed.check_http(&Value::Null).await?;
        let published = owner.request(write_op(list(&reopened["version"]))).await?;
        feed.changed(&public).await?;

        let transfer = owner
            .request(write_op(json!({"op":"transfer","group_id":id,
            "version":published["version"],"target_muse_id":joined["muse_id"]})))
            .await?;
        member
            .request(write_op(json!({"op":"transfer_accept","group_id":id,
            "transfer_id":transfer["transfer_id"],"version":transfer["version"]})))
            .await?;
        let group = &member.request(json!({"op":"groups"})).await?["groups"][0];
        assert_eq!(group["role"], "owner");
        assert_eq!(group["plaza_listed"], true);
        assert_eq!(
            command(port, &a, write_op(unlist(&group["version"]))).await?["code"],
            "forbidden"
        );
        let private = member
            .request(write_op(json!({"op":"update","group_id":id,
                "version":group["version"],"is_public":false})))
            .await?;
        assert_eq!(private["plaza_eligible"], false);
        assert_eq!(private["plaza_listed"], false);
        feed.changed(&Value::Null).await?;
        let open = member
            .request(write_op(json!({"op":"update","group_id":id,
                "version":private["version"],"is_public":true})))
            .await?;
        assert_eq!(open["plaza_offer"], created["plaza_offer"]);
        assert_eq!(open["plaza_listed"], false);
        feed.check_http(&Value::Null).await?;
        let restored = member.request(write_op(list(&open["version"]))).await?;
        feed.changed(&public).await?;
        let prepare = member
            .request(write_op(json!({"op":"dissolve_prepare","group_id":id,
            "version":restored["version"]})))
            .await?;
        member
            .request(write_op(json!({"op":"dissolve","group_id":id,
            "confirmed":true,"confirmation":prepare["confirmation"]})))
            .await?;
        feed.changed(&Value::Null).await?;
        feed.socket.close(None).await?;
        Ok(())
    }
}
