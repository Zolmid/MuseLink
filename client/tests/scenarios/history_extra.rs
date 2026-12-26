// Join-time history and live replay have different lower bounds. Exercise the
// signed subscription directly, without a daemon cursor masking either check.
mod history_extra {
    use super::*;

    pub(super) async fn resume(
        port: u16,
        dir: &TempDir,
        group: &str,
        epoch: &Value,
        since: u64,
    ) -> Result<Socket> {
        let origin = format!("http://127.0.0.1:{port}");
        let path = format!("/groups/{group}/subscribe");
        let key = DeviceKey::from_hex(&fs::read_to_string(dir.path().join("token"))?)
            .context("test device key")?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let proof = key.http_proof(&origin, &path, now, &Uuid::new_v4().to_string());
        let mut request = format!("ws://127.0.0.1:{port}{path}").into_client_request()?;
        let mut auth = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
            "MuseLink {proof}"
        ))?;
        auth.set_sensitive(true);
        request.headers_mut().insert("Authorization", auth);
        let (mut socket, _) = connect_async(request).await?;
        let challenge = next_json(&mut socket).await?;
        let session = challenge["session_id"]
            .as_str()
            .context("missing session")?;
        let payload = json!({"type":"resume","since_seq":since,"epoch":epoch});
        socket
            .send(Message::text(key.sign_frame(
                group,
                session,
                1,
                &payload.to_string(),
            )))
            .await?;
        Ok(socket)
    }

    fn post(group: &str, text: &str) -> Value {
        json!({"op":"post","data":{"group_id":group,"text":text,"client_msg_id":Uuid::new_v4().to_string()}})
    }

    #[tokio::test]
    #[ignore = "requires a disposable local Wrangler server"]
    async fn v2_history_grants_across_reentry_and_replay() -> Result<()> {
        timeout(Duration::from_secs(50), run()).await?
    }

    async fn run() -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "Owner").await?;
        let b = register(port, "", "Same Name").await?;
        let c = register(port, "", "Same Name").await?;
        let owner = Daemon::start(a.path())?;
        let bob = Daemon::start(b.path())?;
        let created = owner
            .request(write_op(json!({"op":"create","group_name":"History"})))
            .await?;
        let group = created["group_id"].as_str().context("group id")?;
        owner
            .request(write_op(json!({"op":"update","group_id":group,"version":1,
            "is_public":true,"join_mode":"open","history_mode":"recent","history_count":1})))
            .await?;
        let join = || write_op(json!({"op":"join","group_id":group,"confirmed":true}));
        let member = bob.request(join()).await?;
        let mut first = post(group, "prior private text");
        first["data"]["attachments"] = json!([{"name":"prior.bin","ref":"file:prior",
            "mime":"application/octet-stream","size":1}]);
        let hidden = bob.request(first.clone()).await?;
        let mut second = post(group, "first visible");
        second["data"]["reply_to"] = hidden["msg_id"].clone();
        let visible = owner.request(second).await?;

        assert_eq!(command(port, &c, join()).await?["status"], "joined");
        let groups = command(port, &c, json!({"op":"groups"})).await?;
        let grant = &groups["groups"][0];
        let epoch = &grant["epoch"];
        assert_eq!(grant["history_after"], 1);
        assert_eq!(grant["live_after"], 2);
        let history = json!({"op":"history","group_id":group,"epoch":epoch});
        let page = command(port, &c, history.clone()).await?;
        assert_eq!(page["messages"].as_array().context("history")?.len(), 1);
        assert_eq!(page["messages"][0]["msg_id"], visible["msg_id"]);
        assert_eq!(page["messages"][0]["quote"], json!({"visible":false}));
        assert!(!page.to_string().contains("Same Name"));
        assert!(!page.to_string().contains("prior"));
        assert!(page["next_before_seq"].is_null());
        let mut invalid = resume(port, &c, group, epoch, 1).await?;
        assert_eq!(next_json(&mut invalid).await?["code"], "invalid_cursor");
        invalid.close(None).await?;
        let mut live = resume(port, &c, group, epoch, 2).await?;
        assert_eq!(next_json(&mut live).await?, json!({"type":"ready","seq":2}));

        let mut third = post(group, "another reply");
        third["data"]["mentions"] = json!([member["muse_id"]]);
        third["data"]["reply_to"] = hidden["msg_id"].clone();
        let sent = owner.request(third.clone()).await?;
        let restricted = next_json(&mut live).await?;
        assert_eq!(restricted["msg_id"], sent["msg_id"]);
        assert_eq!(restricted["quote"], json!({"visible":false}));
        assert_eq!(restricted["mentioned"], false);
        assert!(!restricted.to_string().contains("prior"));
        let mut fourth = post(group, "reply at boundary");
        fourth["data"]["reply_to"] = visible["msg_id"].clone();
        owner.request(fourth).await?;
        let allowed = next_json(&mut live).await?;
        assert_eq!(allowed["quote"]["text"], "first visible");
        assert!(!allowed.to_string().contains("prior"));
        live.close(None).await?;
        let mut replay = resume(port, &c, group, epoch, 2).await?;
        assert_eq!(next_json(&mut replay).await?, restricted);
        assert_eq!(next_json(&mut replay).await?, allowed);
        assert_eq!(
            next_json(&mut replay).await?,
            json!({"type":"ready","seq":4})
        );

        let b_groups = bob.request(json!({"op":"groups"})).await?;
        bob.request(write_op(json!({"op":"leave","group_id":group,
            "epoch":b_groups["groups"][0]["epoch"]})))
            .await?;
        // Retrying the accepted send recovers its receipt after the tagged
        // member leaves, whereas a distinct send rechecks current membership.
        assert_eq!(owner.request(third.clone()).await?, sent);
        third["data"]["client_msg_id"] = json!(Uuid::new_v4().to_string());
        assert_eq!(owner.raw(third).await?["code"], "invalid_mentions");
        let leave = write_op(json!({"op":"leave","group_id":group,"epoch":epoch}));
        assert_eq!(command(port, &c, leave).await?["op"], "leave");
        expect_policy_close(&mut replay).await?;
        owner
            .request(write_op(json!({"op":"update","group_id":group,
            "version":2,"history_mode":"since"})))
            .await?;
        assert_eq!(command(port, &c, join()).await?["status"], "joined");
        assert_eq!(
            command(port, &c, history).await?["code"],
            "stale_membership"
        );
        let stale_cursor = json!({"op":"history","group_id":group,"before_seq":4});
        assert_eq!(
            command(port, &c, stale_cursor).await?["messages"],
            json!([])
        );
        let mut old = resume(port, &c, group, epoch, 4).await?;
        expect_policy_close(&mut old).await?;
        bob.request(join()).await?;
        // A different ID is legal even for exactly the same text and files.
        let mut fresh = first.clone();
        fresh["data"]["client_msg_id"] = json!(Uuid::new_v4().to_string());
        assert_eq!(bob.request(fresh).await?["seq"], 5);
        assert_eq!(bob.raw(first).await?["code"], "stale_membership");
        Ok(())
    }
}
