// This is included by local_cloudflare.rs so all scenarios exercise the same
// disposable Wrangler service, real CLI binary, and private socket setup.
mod chat {
    use super::*;

    type Rpc = Framed<
        tokio::io::Join<tokio::process::ChildStdout, tokio::process::ChildStdin>,
        LinesCodec,
    >;

    async fn rpc_call(rpc: &mut Rpc, id: u32, method: &str, params: Value) -> Result<Value> {
        rpc.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())
            .await?;
        let value: Value = serde_json::from_str(
            &rpc.try_next()
                .await?
                .context("MCP ended before answering")?,
        )?;
        ensure!(
            value["id"] == id && value["error"].is_null(),
            "MCP failed in {method}"
        );
        Ok(value["result"].clone())
    }

    async fn tool(rpc: &mut Rpc, id: u32, name: &str, args: Value) -> Result<Value> {
        let result = rpc_call(rpc, id, "tools/call", json!({"name":name,"arguments":args})).await?;
        ensure!(result["isError"] != true, "{name} rejected its arguments");
        Ok(serde_json::from_str(
            result["content"][0]["text"]
                .as_str()
                .context("missing response")?,
        )?)
    }

    #[tokio::test]
    #[ignore = "requires a disposable local Wrangler server"]
    async fn v2_chat_mcp_control_and_history_share_the_daemon() -> Result<()> {
        let a = register(local_port()?, "", "MCP").await?;
        let daemon = Daemon::start(a.path())?;
        daemon.request(json!({"op":"ping"})).await?;
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_muselink"))
            .arg("mcp")
            .env_remove("MUSELINK_TEST_ADMIN")
            .env("MUSELINK_SOCKET", &daemon.1)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let io = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let mut rpc = Framed::new(io, LinesCodec::new_with_max_length(128 * 1024));
        timeout(Duration::from_secs(40), async {
            rpc_call(
                &mut rpc,
                1,
                "initialize",
                json!({
                    "protocolVersion":"2025-11-25","capabilities":{},
                    "clientInfo":{"name":"muselink-local-test","version":"2"}
                }),
            )
            .await?;
            rpc.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string())
                .await?;
            let inventory = rpc_call(&mut rpc, 2, "tools/list", json!({})).await?;
            for name in ["group_command", "group_history"] {
                let item = inventory["tools"]
                    .as_array()
                    .context("missing tools")?
                    .iter()
                    .find(|t| t["name"] == name)
                    .context("missing v2 tool")?;
                assert_eq!(item["inputSchema"]["type"], "object");
            }
            let create = write_op(json!({"op":"create","locale":"zh-CN","args":{"group_name":"MCP 创建"}}));
            let group = tool(&mut rpc, 3, "group_command", create.clone()).await?;
            let id = group["group_id"].as_str().context("group_id")?;
            let cli = daemon.cli_request(json!({
                "op":"create","locale":"zh-CN","group_name":"MCP 创建","operation_id":create["operation_id"]
            })).await?;
            assert_eq!(cli, group);
            assert_eq!(tool(&mut rpc, 4, "group_command", create.clone()).await?, group);
            let mut english = create;
            english["locale"] = json!("en");
            let mut translated = tool(&mut rpc, 13, "group_command", english).await?;
            assert_ne!(translated["text"], group["text"]);
            assert!(translated["text"].as_str().is_some_and(|s| !s.trim().is_empty()));
            translated["text"] = group["text"].clone();
            assert_eq!(translated, group);
            let policy = &group["group_limits"];
            assert_eq!(policy["min_members"], 3);
            assert_eq!(policy["grace_seconds"], 5 * 86400);
            assert_eq!(policy["warning_before_seconds"], 3 * 86400);
            let limits = tool(&mut rpc, 11, "group_limits", json!({})).await?;
            assert!(limits["file_limits"]["max_file_size_bytes"].is_u64());
            assert_eq!(group["file_limits"], limits["file_limits"]);
            assert!(group["text"].as_str().is_some_and(|s| !s.trim().is_empty()));
            let window = &group["small_group"];
            assert!(window["cycle_id"].as_str().is_some_and(|s| !s.is_empty()));
            let end = window["dissolve_at"].as_i64().context("deadline")?;
            assert_eq!(window["started_at"], end - 5 * 86400);
            assert_eq!(window["warn_at"], end - 3 * 86400);
            assert_eq!(group["member_count"], 1);
            let groups = daemon.request(json!({"op":"groups"})).await?;
            assert_eq!(groups["groups"].as_array().unwrap().len(), 1);
            let mcp = tool(&mut rpc, 12, "group_command", json!({"op":"groups"})).await?;
            for (n, lookup, expected) in [(31, id, 1), (32, "not-a-member", 0)] {
                let result = tool(&mut rpc, n, "group_command",
                    json!({"op":"groups","args":{"group_id":lookup}})).await?;
                assert_eq!(result["groups"].as_array().unwrap().len(), expected);
                if expected == 1 {
                    assert_eq!(result["groups"][0]["group_id"], id);
                }
            }
            let cli = daemon.cli_request(json!({"op":"groups"})).await?;
            let sync = daemon.request(json!({"op":"sync"})).await?;
            for directory in [&groups, &mcp, &cli, &sync] {
                assert!(directory.get("pending_action_ids").is_none());
                assert!(directory.get("events").is_none());
                let item = entry(directory, id)?;
                assert_eq!(item["group_name"], "MCP 创建");
                assert_eq!(item["member_count"], 1);
                assert_eq!(item["small_group"], *window);
            }
            let changed = tool(
                &mut rpc,
                5,
                "group_command",
                write_op(json!({
                    "op":"update","args":{"group_id":id,"version":1,"description":"描述"}
                })),
            )
            .await?;
            assert_eq!(changed["version"], 2);
            let posted = daemon.request(message(id, "按需查看")).await?;
            let history = tool(
                &mut rpc,
                6,
                "group_history",
                json!({"group_id":id,"limit":1}),
            )
            .await?;
            assert_eq!(history["messages"][0]["msg_id"], posted["msg_id"]);
            assert_eq!(history["messages"][0]["delivery"], "history");
            assert_eq!(history["messages"][0]["notify"], false);
            wait_count(&daemon, id, 1).await?;
            let live = tool(&mut rpc, 7, "group_pull", json!({"group_id":id,"limit":1})).await?;
            assert_eq!(live["messages"][0]["msg_id"], posted["msg_id"]);
            assert_eq!(live["messages"][0]["delivery"], "realtime");
            assert_eq!(live["count"], 1);
            let acked = tool(
                &mut rpc,
                8,
                "group_ack",
                json!({
                    "receipt":live["receipt"],"msg_ids":[posted["msg_id"]]
                }),
            )
            .await?;
            assert_eq!(acked["count"], 1);
            assert_eq!(
                daemon
                    .request(json!({"op":"unread_count","group_id":id}))
                    .await?["count"],
                0
            );
            // Two escaped UTF-8 messages exceed one page's byte budget even
            // though their count fits. The exclusive cursor must not skip one.
            let large = "早\n".repeat(7000);
            let middle = daemon.request(message(id, &large)).await?;
            let newest = daemon.request(message(id, &large)).await?;
            let top = tool(
                &mut rpc,
                9,
                "group_history",
                json!({"group_id":id,"limit":50}),
            )
            .await?;
            assert_eq!(top["messages"].as_array().unwrap().len(), 1);
            assert_eq!(top["messages"][0]["msg_id"], newest["msg_id"]);
            assert_eq!(top["messages"][0]["text"], large);
            assert_eq!(top["next_before_seq"], newest["seq"]);
            let rest = tool(
                &mut rpc,
                10,
                "group_history",
                json!({"group_id":id,
                "limit":50,"before_seq":top["next_before_seq"]}),
            )
            .await?;
            assert_eq!(rest["messages"].as_array().unwrap().len(), 2);
            assert_eq!(rest["messages"][0]["msg_id"], middle["msg_id"]);
            assert_eq!(rest["messages"][1]["msg_id"], posted["msg_id"]);
            assert!(rest["next_before_seq"].is_null());
            wait_count(&daemon, id, 2).await?;
            drop(rpc);
            ensure!(child.wait().await?.success(), "MCP did not shut down");
            Ok(())
        })
        .await?
    }

    async fn write(d: &Daemon, req: Value) -> Result<Value> {
        let op = req["op"].clone();
        let reply = d.request(write_op(req)).await?;
        assert_eq!(reply["op"], op);
        Ok(reply)
    }

    async fn room(owner: &Daemon, mode: &str, count: usize) -> Result<String> {
        let created = write(owner, json!({"op":"create","group_name":"同名群"})).await?;
        let id = created["group_id"].as_str().context("group_id")?;
        change_history(owner, id, 1, mode, count).await?;
        Ok(id.to_owned())
    }

    async fn change_history(
        owner: &Daemon,
        id: &str,
        version: u64,
        mode: &str,
        count: usize,
    ) -> Result<()> {
        let result = write(
            owner,
            json!({"op":"update","group_id":id,"version":version,
            "is_public":true,"join_mode":"open","history_mode":mode,"history_count":count,
            "confirm_history":true}),
        )
        .await?;
        assert_eq!(result["version"], version + 1);
        Ok(())
    }

    fn entry<'a>(snapshot: &'a Value, id: &str) -> Result<&'a Value> {
        snapshot["groups"]
            .as_array()
            .context("no directory")?
            .iter()
            .find(|g| g["group_id"] == id)
            .context("not a member")
    }

    async fn join_room(d: &Daemon, id: &str) -> Result<Value> {
        let joined = write(d, json!({"op":"join","group_id":id,"confirmed":true})).await?;
        assert_eq!(joined["status"], "joined");
        let groups = d.request(json!({"op":"groups"})).await?;
        Ok(entry(&groups, id)?.clone())
    }

    async fn wait_count(d: &Daemon, id: &str, n: u64) -> Result<()> {
        timeout(Duration::from_secs(20), async {
            loop {
                let count = d
                    .request(json!({"op":"unread_count","group_id":id}))
                    .await?;
                if count["count"].as_u64().context("missing count")? >= n {
                    ensure!(count["count"] == n, "unexpected duplicate");
                    return Ok(());
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await?
    }

    async fn batch(d: &Daemon, mut options: Value) -> Result<(Vec<Value>, Value)> {
        options["op"] = json!("pull");
        options["with_receipt"] = json!(true);
        timeout(Duration::from_secs(10), async {
            let stream = UnixStream::connect(&d.1).await?;
            let mut lines = Framed::new(stream, LinesCodec::new_with_max_length(128 * 1024));
            lines.send(options.to_string()).await?;
            let mut items = vec![];
            loop {
                let response: Value =
                    serde_json::from_str(&lines.try_next().await?.context("incomplete batch")?)?;
                if response["op"] == "end" {
                    assert_eq!(response["count"], items.len());
                    assert_eq!(response["receipt"].is_string(), !items.is_empty());
                    return Ok((items, response["receipt"].clone()));
                }
                ensure!(
                    response["op"] == "msg",
                    "unexpected frame {}",
                    response["op"]
                );
                items.push(response["data"].clone());
            }
        })
        .await?
    }

    fn message(id: &str, text: &str) -> Value {
        json!({"op":"post","data":{"group_id":id,"text":text,"client_msg_id":Uuid::new_v4().to_string()}})
    }

    async fn acknowledge(d: &Daemon, items: &[Value], receipt: Value) -> Result<()> {
        let ids: Vec<_> = items.iter().map(|m| m["msg_id"].clone()).collect();
        let response = d
            .request(json!({"op":"ack","msg_ids":ids,"receipt":receipt}))
            .await?;
        assert_eq!(response["count"], items.len());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a disposable local Wrangler server"]
    async fn v2_chat_sources_aliases_mentions_and_same_group_replies() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "创建者").await?;
        let b = register(port, "", "同名成员").await?;
        let c = register(port, "", "同名成员").await?;
        let owner = Daemon::start(a.path())?;
        let bob = Daemon::start(b.path())?;
        let carol = Daemon::start(c.path())?;
        let first = room(&owner, "since", 0).await?;
        let second = room(&owner, "since", 0).await?;
        assert_ne!(first, second);
        let membership = join_room(&bob, &first).await?;
        join_room(&bob, &second).await?;
        join_room(&carol, &first).await?;
        let bob_id = bob.request(json!({"op":"groups"})).await?["muse_id"].clone();
        let members = owner
            .request(json!({"op":"members","group_id":first}))
            .await?;
        let peers: Vec<_> = members["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["muse_name"] == "同名成员")
            .collect();
        assert_eq!(peers.len(), 2);
        assert_ne!(peers[0]["muse_id"], peers[1]["muse_id"]);
        let bob_entry = peers
            .iter()
            .find(|m| m["muse_id"] == bob_id)
            .context("missing named member")?;
        assert_eq!(bob_entry["epoch"], membership["epoch"]);
        let prefs = write(
            &bob,
            json!({"op":"preferences","group_id":first,
            "epoch":membership["epoch"],"preference_version":membership["preference_version"],
            "alias":"只有乙可见","notify":"mute"}),
        )
        .await?;
        for other in [&owner, &carol] {
            let groups = other.request(json!({"op":"groups"})).await?;
            assert!(!groups.to_string().contains("只有乙可见"));
            let hidden = other
                .request(json!({"op":"groups","query":"只有乙"}))
                .await?;
            assert_eq!(hidden["groups"], json!([]));
        }
        let candidates = bob.request(json!({"op":"groups","query":"同名群"})).await?;
        assert_eq!(candidates["groups"].as_array().unwrap().len(), 2);
        for selector in [
            json!({"op":"groups","query":" 只有乙 "}),
            json!({"op":"groups","group_id":first}),
            json!({"op":"groups","group_number":membership["group_number"]}),
        ] {
            let result = bob.cli_request(selector).await?;
            assert_eq!(result["groups"].as_array().unwrap().len(), 1);
            assert_eq!(result["groups"][0]["group_id"], first);
        }
        let invalid = bob
            .raw(json!({"op":"groups","group_id":first,"query":"同名群"}))
            .await?;
        assert_eq!(invalid["code"], "invalid_group");
        let mine = owner
            .request(json!({"op":"groups","group_id":first}))
            .await?;
        let mine = entry(&mine, &first)?;
        write(
            &owner,
            json!({"op":"preferences","group_id":first,
            "epoch":mine["epoch"],"preference_version":mine["preference_version"],
            "alias":"仅群主可见"}),
        )
        .await?;
        let invite = write(&owner, json!({"op":"invite_create","group_id":first})).await?;
        let preview = carol
            .request(json!({"op":"invite_preview","code":invite["code"]}))
            .await?;
        ensure!(
            invite["text"]
                .as_str()
                .is_some_and(|text| text.contains("同名群"))
        );
        assert_eq!(preview["group_name"], "同名群");
        for response in [&invite, &preview] {
            let body = response.to_string();
            ensure!(!body.contains("只有乙可见") && !body.contains("仅群主可见"));
        }
        // Filtering down to one membership must keep both subscriptions live.
        let mut post = message(&first, "同样的正文");
        post["data"]["mentions"] = json!([bob_id]);
        let original = owner.request(post.clone()).await?;
        assert_eq!(owner.request(post).await?, original);
        let another = owner.request(message(&second, "同样的正文")).await?;
        wait_count(&bob, &first, 1).await?;
        wait_count(&bob, &second, 1).await?;
        wait_count(&carol, &first, 1).await?;
        let muted = batch(&bob, json!({"group_id":first,"wake_only":true})).await?;
        assert!(muted.0.is_empty());
        let info = bob.request(json!({"op":"groups"})).await?;
        assert_eq!(entry(&info, &first)?["mention_count"], 1);
        assert_eq!(entry(&info, &first)?["unread_count"], 1);
        let (all, receipt) = batch(&bob, json!({})).await?;
        let messages: Vec<_> = all.iter().filter(|m| m["delivery"] == "realtime").collect();
        assert_eq!(messages.len(), 2);
        for m in messages {
            assert_eq!(m["group_name"], "同名群");
            assert_eq!(m["sender"]["muse_name"], "创建者");
            assert!(m["sender"]["person_id"].is_string());
            if m["group_id"] == first {
                assert_eq!(m["msg_id"], original["msg_id"]);
                assert_eq!(m["alias"], "只有乙可见");
                assert_eq!(m["mentioned"], true);
                assert_eq!(m["notify"], false);
            } else {
                assert_eq!(m["group_id"], second);
                assert_eq!(m["msg_id"], another["msg_id"]);
                assert_eq!(m["mentioned"], false);
            }
        }
        acknowledge(&bob, &all, receipt).await?;
        let other = batch(&carol, json!({"group_id":first})).await?.0;
        assert_eq!(other[0]["mentioned"], false);
        assert!(!json!(other).to_string().contains("只有乙可见"));
        let mut cross = message(&second, "跨群");
        cross["data"]["reply_to"] = original["msg_id"].clone();
        assert_eq!(owner.raw(cross).await?["code"], "invalid_reply");
        let mut invalid = message(&first, "按显示名");
        invalid["data"]["mentions"] = json!(["同名成员"]);
        assert_eq!(owner.raw(invalid).await?["code"], "invalid_mentions");
        write(
            &bob,
            json!({"op":"preferences","group_id":first,
            "epoch":membership["epoch"],"preference_version":prefs["preference_version"],
            "alias":"","notify":"mentions"}),
        )
        .await?;
        let cleared = bob.request(json!({"op":"groups","query":"只有乙"})).await?;
        assert_eq!(cleared["groups"], json!([]));
        let mut reply = message(&first, "相同引用，可独立发言");
        reply["data"]["reply_to"] = original["msg_id"].clone();
        let one = bob.request(reply.clone()).await?;
        assert_eq!(bob.request(reply.clone()).await?, one);
        reply["data"]["client_msg_id"] = json!(Uuid::new_v4().to_string());
        let two = bob.request(reply).await?;
        assert_ne!(one["msg_id"], two["msg_id"]);
        assert_eq!(two["seq"], one["seq"].as_u64().unwrap() + 1);
        let mut back = message(&first, "回复乙");
        back["data"]["reply_to"] = two["msg_id"].clone();
        owner.request(back).await?;
        wait_count(&bob, &first, 3).await?;
        let (alerts, _) = batch(&bob, json!({"group_id":first,"wake_only":true})).await?;
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0]["replied_to_me"], true);
        assert_eq!(alerts[0]["group_id"], first);
        assert_ne!(alerts[0]["alias"], "只有乙可见");
        write(
            &owner,
            json!({"op":"update","group_id":first,"version":2,
            "group_name":"改名后","announcement":"新公告"}),
        )
        .await?;
        let directory = bob.request(json!({"op":"sync"})).await?;
        assert_eq!(entry(&directory, &first)?["announcement_changed"], true);
        assert_eq!(entry(&directory, &first)?["group_name"], "改名后");
        let (wake, _) = batch(&bob, json!({"personal_only":true,"wake_only":true})).await?;
        assert!(wake.is_empty());
        let (manual, ticket) = batch(&bob, json!({"personal_only":true})).await?;
        for subtype in ["group_renamed", "announcement_changed"] {
            let ev = manual
                .iter()
                .find(|m| m["subtype"] == subtype)
                .context("missing quiet group event")?;
            assert_eq!(ev["group_id"], first);
            assert_eq!(ev["recipient_epoch"], membership["epoch"]);
            assert_eq!(ev["notify"], false);
        }
        acknowledge(&bob, &manual, ticket).await?;
        let directory = bob.request(json!({"op":"groups"})).await?;
        assert_eq!(entry(&directory, &first)?["announcement_changed"], false);
        let old = bob
            .request(json!({"op":"history","group_id":first,"msg_id":original["msg_id"]}))
            .await?;
        assert_eq!(old["messages"][0]["group_name"], "同名群");
        assert_eq!(old["messages"][0]["delivery"], "history");
        let mut everyone = message(&first, "全体提醒");
        everyone["data"]["mentions"] = json!(["@all"]);
        assert_eq!(bob.raw(everyone.clone()).await?["code"], "invalid_mentions");
        let alert = owner.request(everyone.clone()).await?;
        assert_eq!(owner.request(everyone.clone()).await?, alert);
        everyone["data"]["client_msg_id"] = json!(Uuid::new_v4().to_string());
        assert_eq!(owner.raw(everyone).await?["code"], "mention_rate_limited");
        wait_count(&bob, &first, 4).await?;
        let (alerts, _) = batch(&bob, json!({"group_id":first,"wake_only":true})).await?;
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0]["msg_id"], alert["msg_id"]);
        assert_eq!(alerts[0]["group_name"], "改名后");
        assert_eq!(alerts[0]["mentioned"], true);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a disposable local Wrangler server"]
    async fn v2_chat_history_rejoin_revoke_restart_and_fresh_runtime() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "A").await?;
        let b = register(port, "", "B").await?;
        let owner = Daemon::start(a.path())?;
        let bob = Daemon::start(b.path())?;
        let g = room(&owner, "since", 0).await?;
        let mut old_post = message(&g, "仅旧成员能见");
        old_post["data"]["attachments"] = json!([{
            "name":"hidden.bin", "ref":"file:old", "mime":"application/octet-stream","size":1
        }]);
        let hidden = owner.request(old_post).await?;
        owner.request(message(&g, "第二条")).await?;
        let prior = join_room(&bob, &g).await?;
        assert_eq!(prior["live_after"], 2);
        assert_eq!(prior["history_after"], 2);
        let mut quoted = message(&g, "引用第一条");
        quoted["data"]["reply_to"] = hidden["msg_id"].clone();
        owner.request(quoted).await?;
        wait_count(&bob, &g, 1).await?;
        let (batch1, receipt) = batch(&bob, json!({"group_id":g})).await?;
        assert_eq!(batch1[0]["seq"], 3);
        assert_eq!(batch1[0]["quote"], json!({"visible":false}));
        let (personal, old_events_receipt) = batch(&bob, json!({"personal_only":true})).await?;
        let old_notice = personal
            .iter()
            .find(|m| m["subtype"] == "member_joined" && m["recipient_epoch"] == prior["epoch"])
            .context("no join notice before departure")?;
        assert!(!batch1[0].to_string().contains("仅旧成员能见"));
        assert!(!batch1[0].to_string().contains("file:old"));
        let detail = bob
            .request(json!({"op":"history","group_id":g,
            "msg_id":batch1[0]["msg_id"]}))
            .await?;
        assert_eq!(detail["messages"][0]["quote"], json!({"visible":false}));
        assert!(!detail.to_string().contains("file:old"));
        let denied = bob
            .raw(json!({"op":"history","group_id":g,"msg_id":hidden["msg_id"]}))
            .await?;
        assert_eq!(denied["code"], "not_found");
        let mut unauthorized = message(&g, "不可引用");
        unauthorized["data"]["reply_to"] = hidden["msg_id"].clone();
        // Ensure this socket has completed its signed resume before testing a rejection.
        bob.request(message(&g, "已上线")).await?;
        assert_eq!(bob.raw(unauthorized).await?["code"], "invalid_reply");
        let leave = write_op(json!({"op":"leave","group_id":g,"epoch":prior["epoch"]}));
        let result = bob.request(leave.clone()).await?;
        assert_eq!(bob.request(leave).await?, result);
        assert_eq!(
            bob.request(json!({"op":"unread_count","group_id":g}))
                .await?["count"],
            0
        );
        assert_eq!(
            bob.request(json!({"op":"ack","receipt":receipt,"msg_ids":[batch1[0]["msg_id"]]}))
                .await?["count"],
            0
        );
        assert_eq!(
            bob.request(
                json!({"op":"ack","receipt":old_events_receipt,"msg_ids":[old_notice["msg_id"]]})
            )
            .await?["count"],
            0
        );
        assert_eq!(bob.raw(message(&g, "离群后")).await?["op"], "error");
        assert_eq!(
            bob.raw(json!({"op":"history","group_id":g})).await?["op"],
            "error"
        );
        owner.request(message(&g, "离群期间")).await?;
        let since = join_room(&bob, &g).await?;
        assert_ne!(since["epoch"], prior["epoch"]);
        assert_eq!(since["history_after"], 5);
        assert_eq!(
            bob.request(json!({"op":"history","group_id":g})).await?["messages"],
            json!([])
        );
        let stale = bob
            .raw(write_op(
                json!({"op":"leave","group_id":g,"epoch":prior["epoch"]}),
            ))
            .await?;
        assert_eq!(stale["code"], "conflict");
        change_history(&owner, &g, 2, "recent", 2).await?;
        assert_eq!(
            bob.request(json!({"op":"history","group_id":g})).await?["messages"],
            json!([])
        );
        write(
            &bob,
            json!({"op":"leave","group_id":g,"epoch":since["epoch"]}),
        )
        .await?;
        let recent = join_room(&bob, &g).await?;
        assert_eq!(recent["history_after"], 3);
        let page = bob
            .request(json!({"op":"history","group_id":g,"limit":1}))
            .await?;
        assert_eq!(page["messages"][0]["seq"], 5);
        assert_eq!(page["messages"][0]["delivery"], "history");
        assert_eq!(page["messages"][0]["notify"], false);
        assert_eq!(page["next_before_seq"], 5);
        let tail = bob
            .request(json!({"op":"history","group_id":g,"before_seq":page["next_before_seq"]}))
            .await?;
        assert_eq!(tail["messages"].as_array().unwrap().len(), 1);
        assert_eq!(tail["messages"][0]["seq"], 4);
        assert!(tail["next_before_seq"].is_null());
        assert_eq!(
            bob.request(json!({"op":"unread_count","group_id":g}))
                .await?["count"],
            0
        );
        write(
            &bob,
            json!({"op":"leave","group_id":g,"epoch":recent["epoch"]}),
        )
        .await?;
        change_history(&owner, &g, 3, "recent", 100).await?;
        let wide = join_room(&bob, &g).await?;
        assert_eq!(wide["history_after"], 0);
        write(
            &bob,
            json!({"op":"leave","group_id":g,"epoch":wide["epoch"]}),
        )
        .await?;
        change_history(&owner, &g, 4, "all", 0).await?;
        let full = join_room(&bob, &g).await?;
        assert_eq!(full["history_after"], 0);
        let all = bob.request(json!({"op":"history","group_id":g})).await?;
        assert_eq!(all["messages"][4]["attachments"][0]["ref"], "file:old");
        assert_eq!(all["messages"].as_array().unwrap().len(), 5);
        assert_eq!(all["messages"][2]["quote"]["visible"], true);
        assert_eq!(all["messages"][2]["quote"]["text"], "仅旧成员能见");
        assert_eq!(
            bob.request(json!({"op":"unread_count","group_id":g}))
                .await?["count"],
            0
        );
        drop(bob);
        let offline = owner.request(message(&g, "离线新消息")).await?;
        let restarted = Daemon::start(b.path())?;
        wait_count(&restarted, &g, 1).await?;
        let (received, ticket) = batch(&restarted, json!({"group_id":g})).await?;
        assert_eq!(received[0]["msg_id"], offline["msg_id"]);
        acknowledge(&restarted, &received, ticket).await?;
        let (events, ticket) = batch(&restarted, json!({"personal_only":true})).await?;
        assert!(events.iter().any(|ev| ev["subtype"] == "member_left" && ev["recipient_epoch"] == prior["epoch"]));
        assert!(
            events.iter().all(
                |ev| ev["subtype"] != "member_joined" || ev["recipient_epoch"] == full["epoch"]
            )
        );
        acknowledge(&restarted, &events, ticket).await?;
        drop(restarted);
        // Simulate loss of local state without copying the old queue. The same
        // credential is used only after the former daemon has fully stopped.
        let fresh = tempfile::tempdir_in("/tmp")?;
        fs::set_permissions(fresh.path(), fs::Permissions::from_mode(0o700))?;
        fs::copy(b.path().join("token"), fresh.path().join("token"))?;
        let cfg = fs::read_to_string(b.path().join("config.toml"))?.replace(
            &b.path().display().to_string(),
            &fresh.path().display().to_string(),
        );
        fs::write(fresh.path().join("config.toml"), cfg)?;
        let recovered = Daemon::start(fresh.path())?;
        let restored = recovered.request(json!({"op":"groups"})).await?;
        assert_eq!(entry(&restored, &g)?["epoch"], full["epoch"]);
        assert_eq!(
            recovered.request(json!({"op":"unread_count"})).await?["count"],
            0
        );
        assert_eq!(
            recovered
                .request(json!({"op":"history","group_id":g}))
                .await?["messages"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
        owner.request(message(&g, "换机后")).await?;
        wait_count(&recovered, &g, 1).await?;
        write(
            &owner,
            json!({"op":"remove","version":5,"group_id":g,"target_muse_id":restored["muse_id"]}),
        )
        .await?;
        let directory = recovered.request(json!({"op":"sync"})).await?;
        assert_eq!(directory["groups"], json!([]));
        assert_eq!(
            recovered
                .request(json!({"op":"unread_count","group_id":g}))
                .await?["count"],
            0
        );
        assert_eq!(recovered.raw(message(&g, "移除后")).await?["op"], "error");
        Ok(())
    }
}
