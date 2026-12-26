mod governance {
    use super::*;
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
        assert_eq!(listing["groups"][0]["join_mode"], "invite");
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
        let accepted = run(port, &c, accept).await?;
        assert_eq!(accepted["official_status"], "unverified");
        assert_eq!(
            command(port, &c, link.clone()).await?["next_tool"],
            "connection.invite accept"
        );
        assert_eq!(command(port, &b, link).await?["op"], "error");
        let report = |v: u64, peer: &Value, conn: &str| {
            json!({"op":"connect_report","group_id":gid,"request_id":rid,"version":v,
        "owner_authorized":true,"identity_verified":true,"official_state":"connected","peer_muse_id":peer,"official_connection_id":conn})
        };
        forbidden(port, &a, report(2, &bid, "a-official")).await?;
        let unknown=run(port,&a,json!({"op":"connect_report","group_id":gid,"request_id":rid,"version":2,"official_state":"unknown"})).await?;
        assert_eq!(unknown["message"], "请在官方渠道核实");
        let only = run(port, &a, report(3, &cid, "a-official")).await?;
        assert_eq!(only["official_status"], "unverified");
        let both = run(port, &c, report(4, &aid, "c-official")).await?;
        assert_eq!(both["official_status"], "both_reported_connected");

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
        let old = run(
            port,
            &a,
            json!({"op":"dissolve_prepare","group_id":gid,"version":3}),
        )
        .await?;
        assert_eq!(old["member_count"], 3);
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
            assert!(!v.to_string().contains(other));
        }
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
        run(
            port,
            &a,
            json!({"op":"remove","group_id":gid,"version":3,"target_muse_id":bid,"ban":true}),
        )
        .await?;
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
        let t = run(
            port,
            &a,
            json!({"op":"transfer","group_id":gid,"version":3,"target_muse_id":bid}),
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
