// Both transports must use one ordered Room log, one set of recipient views
// and one receipt per logical post. Exercise them without the daemon cache.
mod transport {
    use super::*;

    const CHAT: &str = "/v1/chat";

    fn key(dir: &TempDir) -> Result<DeviceKey> {
        DeviceKey::from_hex(&fs::read_to_string(dir.path().join("token"))?)
            .context("fixture device key")
    }

    async fn chat(port: u16, key: &DeviceKey, request: &Value) -> Result<Value> {
        Ok(signed_post(port, key, CHAT, request)?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    fn post(group: &str, epoch: &Value, text: &str) -> Value {
        json!({"op":"chat_post","group_id":group,"epoch":epoch,
            "frame":{"type":"post","client_msg_id":Uuid::new_v4().to_string(),"text":text}})
    }

    fn pull(group: &str, epoch: &Value, since: u64) -> Value {
        json!({"op":"chat_pull","group_id":group,"epoch":epoch,"since_seq":since})
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn signed_chat_fallback_shares_room_delivery_and_receipts() -> Result<()> {
        timeout(Duration::from_secs(80), exercise()).await?
    }

    async fn exercise() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "Sender").await?;
        let b = register(port, "", "Reader").await?;
        let owner = key(&a)?;
        let member = key(&b)?;
        let created = command(
            port,
            &a,
            write_op(json!({"op":"create","group_name":"Transport",
            "is_public":true,"join_mode":"open"})),
        )
        .await?;
        let group = created["group_id"].as_str().context("group id")?;
        let epoch = &created["epoch"];
        let first = post(group, epoch, "Before the reader joined");

        // A proof binds the bytes, route and one nonce. Concurrent reuse of
        // a proof differs from a fresh proof for the same logical message.
        let mut modified = first.clone();
        modified["frame"]["text"] = json!("Different text");
        let invalid = signed_post(port, &owner, CHAT, &first)?
            .body(serde_json::to_vec(&modified)?)
            .send()
            .await?;
        assert_eq!(invalid.status(), 401);
        let wrong_route = signed_post(port, &owner, "/v1/command", &first)?.build()?;
        let rejected = http()?
            .post(format!("http://127.0.0.1:{port}{CHAT}"))
            .headers(wrong_route.headers().clone())
            .body(serde_json::to_vec(&first)?)
            .send()
            .await?;
        assert_eq!(rejected.status(), 401);
        assert_eq!(
            command(port, &a, first.clone()).await?["code"],
            "unsupported"
        );
        assert_eq!(
            chat(
                port,
                &owner,
                &json!({"op":"groups","group_id":group,"epoch":epoch})
            )
            .await?["code"],
            "unsupported"
        );
        let once = signed_post(port, &owner, CHAT, &first)?;
        let (one, two) =
            tokio::try_join!(once.try_clone().context("signed body")?.send(), once.send())?;
        let (accepted, replayed) = if one.status().is_success() {
            (one, two)
        } else {
            (two, one)
        };
        assert_eq!(replayed.status(), 403);
        let original: Value = accepted.error_for_status()?.json().await?;
        assert_eq!(original["op"], "posted");
        assert_eq!(original["seq"], 1);
        assert_eq!(original["client_msg_id"], first["frame"]["client_msg_id"]);
        assert_eq!(chat(port, &owner, &first).await?, original);
        assert_eq!(chat(port, &owner, &modified).await?["code"], "id_conflict");
        let (broadcast, retry) = file_posts::post(port, &a, group, &first["frame"]).await?;
        assert!(broadcast.is_none());
        assert_eq!(retry["type"], "posted");
        assert_eq!(retry["msg_id"], original["msg_id"]);
        assert_eq!(retry["seq"], original["seq"]);

        for body in [&first, &pull(group, epoch, 0)] {
            assert_eq!(chat(port, &member, body).await?["code"], "forbidden");
        }
        let join = || write_op(json!({"op":"join","group_id":group,"confirmed":true}));
        let joined = command(port, &b, join()).await?;
        assert_eq!(joined["status"], "joined");
        let directory = command(port, &b, json!({"op":"groups"})).await?;
        let grant = &directory["groups"][0];
        let reader_epoch = &grant["epoch"];
        assert_eq!(grant["live_after"], 1);
        let mut reader = history_extra::resume(port, &b, group, reader_epoch, 1).await?;
        assert_eq!(
            next_json(&mut reader).await?,
            json!({"type":"ready","seq":1})
        );

        // HTTP catch-up must produce the same per-recipient projection as WS.
        let mut second = post(group, epoch, "Reply");
        second["frame"]["reply_to"] = original["msg_id"].clone();
        second["frame"]["mentions"] = json!([joined["muse_id"]]);
        let (_, ws_receipt) = file_posts::post(port, &a, group, &second["frame"]).await?;
        let live = next_json(&mut reader).await?;
        assert_eq!(live["seq"], 2);
        assert_eq!(live["delivery"], "realtime");
        assert_eq!(live["mentioned"], true);
        assert_eq!(live["quote"], json!({"visible":false}));
        assert!(!live.to_string().contains("Before the reader joined"));
        let retry = chat(port, &owner, &second).await?;
        assert_eq!(retry["msg_id"], ws_receipt["msg_id"]);
        assert_eq!(retry["seq"], 2);
        let read = pull(group, reader_epoch, 1);
        let once = signed_post(port, &member, CHAT, &read)?;
        let page: Value = once
            .try_clone()
            .context("signed pull")?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(once.send().await?.status(), 403);
        assert_eq!(page["op"], "chat_pull");
        assert_eq!(page["group_id"], group);
        assert_eq!(page["epoch"], *reader_epoch);
        assert_eq!(page["messages"], json!([live]));
        assert_eq!(page["next_seq"], 2);
        assert_eq!(page["has_more"], false);
        for since in [0, 3] {
            assert_eq!(
                chat(port, &member, &pull(group, reader_epoch, since)).await?["code"],
                "invalid_cursor"
            );
        }
        let mut invalid_mention = post(group, reader_epoch, "Notify everyone");
        invalid_mention["frame"]["mentions"] = json!(["@all"]);
        assert_eq!(
            chat(port, &member, &invalid_mention).await?["code"],
            "invalid_mentions"
        );
        let third = post(group, reader_epoch, "HTTP to WS");
        let via_http = chat(port, &member, &third).await?;
        let broadcast = next_json(&mut reader).await?;
        assert_eq!(broadcast["msg_id"], via_http["msg_id"]);
        assert_eq!(broadcast["seq"], 3);
        assert_eq!(
            chat(port, &member, &pull(group, reader_epoch, 2)).await?["messages"],
            json!([broadcast])
        );
        reader.close(None).await?;

        let departed = command(
            port,
            &b,
            write_op(json!({"op":"leave","group_id":group,"epoch":reader_epoch})),
        )
        .await?;
        assert_eq!(departed["op"], "leave");
        for body in [&third, &read] {
            assert_eq!(chat(port, &member, body).await?["code"], "forbidden");
        }
        assert_eq!(command(port, &b, join()).await?["status"], "joined");
        let rejoined = command(port, &b, json!({"op":"groups"})).await?;
        let next = &rejoined["groups"][0]["epoch"];
        assert_ne!(reader_epoch, next);
        for body in [&third, &read, &post(group, reader_epoch, "Delayed send")] {
            assert_eq!(chat(port, &member, body).await?["code"], "stale_membership");
        }
        let mut stale = third;
        stale["epoch"] = next.clone();
        assert_eq!(
            chat(port, &member, &stale).await?["code"],
            "stale_membership"
        );
        assert_eq!(
            chat(port, &member, &pull(group, next, 2)).await?["code"],
            "invalid_cursor"
        );

        // Page across both row and byte boundaries. Lost receipts, rejected
        // calls and cross-transport retries must not leave gaps or duplicates.
        let mut expected = Vec::new();
        let large = "x".repeat(32 * 1024);
        for i in 0..163 {
            let text = if i < 129 { "same text, new ID" } else { &large };
            let result = chat(port, &owner, &post(group, epoch, text)).await?;
            assert_eq!(result["op"], "posted", "{:?}", result["code"]);
            assert_eq!(result["seq"], 4 + i);
            expected.push(result["msg_id"].clone());
        }
        let mut since = 3;
        let mut count = 0;
        while count < expected.len() {
            let result = chat(port, &member, &pull(group, next, since)).await?;
            let rows = result["messages"].as_array().context("catch-up page")?;
            ensure!(!rows.is_empty() && rows.len() <= 128);
            if count == 0 {
                assert_eq!(rows.len(), 128)
            }
            if count == 128 {
                assert_eq!(result["has_more"], true)
            }
            for item in rows {
                since += 1;
                assert_eq!(item["seq"], since);
                assert_eq!(item["msg_id"], expected[count]);
                assert_eq!(item["epoch"], *next);
                count += 1;
            }
            assert_eq!(result["next_seq"], since);
            assert_eq!(result["has_more"], count < expected.len());
        }
        let end = chat(port, &member, &pull(group, next, since)).await?;
        assert_eq!(end["next_seq"], since);
        assert_eq!(end["has_more"], false);
        assert_eq!(end["messages"], json!([]));
        Ok(())
    }
}
