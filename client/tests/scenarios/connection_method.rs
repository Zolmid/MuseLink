// Two private participants with the same display name as a third Muse.
// No official tool is invoked here. All official observations are synthetic.
#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn v2_private_named_handoff_and_membership_lifetime() -> Result<()> {
    let port = local_port()?;
    let mut matrix = WriteMatrix {
        port,
        covered: Default::default(),
    };
    let a = register(port, "", "First").await?;
    let b = register(port, "", "Same").await?;
    let c = register(port, "", "Same").await?;
    let group = matrix
        .verify(&a, json!({"op":"create","group_name":"Private handoff"}))
        .await?;
    let g = &group["group_id"];
    let aid = &group["owner_muse_id"];
    matrix
        .verify(
            &a,
            json!({"op":"update","group_id":g,"version":1,"is_public":true,"join_mode":"open"}),
        )
        .await?;
    let join = || json!({"op":"join","group_id":g,"confirmed":true});
    matrix.verify(&b, join()).await?;
    matrix.verify(&c, join()).await?;
    let current = command(port, &c, json!({"op":"groups"})).await?;
    let cid = &current["muse_id"];
    let epoch = &current["groups"][0]["epoch"];
    let req = json!({"op":"connect_request","group_id":g,"method":"name",
        "target_muse_id":cid,"target_epoch":epoch,"owner_authorized":true,"target_confirmed":true});
    for (k, v) in [
        ("method", json!("other")),
        ("method", Value::Null),
        ("owner_authorized", json!(false)),
        ("target_confirmed", json!(false)),
        ("target_epoch", json!("ended")),
        ("official_link", json!("https://official.invalid/example")),
    ] {
        let mut bad = req.clone();
        bad[k] = v;
        ensure!(
            command(port, &a, write_op(bad)).await?["op"] == "error",
            "accepted invalid named request: {k}"
        );
    }
    let opened = matrix.verify(&a, req.clone()).await?;
    let id = &opened["request_id"];
    let check = || json!({"op":"connect_status","group_id":g,"request_id":id});
    let link = || json!({"op":"connect_link","group_id":g,"request_id":id});
    let pending = json!({"op":"pending"});
    let sync = json!({"op":"sync","after":0});
    ensure!(command(port, &b, check()).await?["op"] == "error");
    ensure!(
        !command(port, &b, sync.clone())
            .await?
            .to_string()
            .contains(id.as_str().unwrap())
    );
    ensure!(command(port, &b, pending.clone()).await?["items"] == json!([]));
    let inbox = command(port, &c, pending.clone()).await?;
    ensure!(inbox["items"].as_array().unwrap().len() == 1 && inbox["items"][0]["method"] == "name");
    let notice = command(port, &c, sync.clone()).await?;
    let event = notice["events"]
        .as_array()
        .context("personal events")?
        .iter()
        .find(|event| event["subtype"] == "connect_request" && event["request_id"] == *id)
        .context("missing private handoff notification")?;
    ensure!(event["event_id"].is_string() && event["event_id"] == event["msg_id"]);
    let ack = json!({"op":"event_ack","event_ids":[event["event_id"]]});
    // Only the receiving Muse's ACK can update delivery. The business
    // decision and its version must not change when the message is handled.
    matrix.verify(&a, ack.clone()).await?;
    ensure!(command(port, &a, check()).await?["delivery"] == "queued");
    matrix.verify(&c, ack).await?;
    for side in [&a, &c] {
        let state = command(port, side, check()).await?;
        ensure!(
            state["delivery"] == "acknowledged"
                && state["status"] == "pending"
                && state["official_status"] == "unverified"
                && state["version"] == 1
        );
    }
    ensure!(command(port, &b, check()).await?["op"] == "error");
    ensure!(command(port, &c, pending.clone()).await?["items"] == inbox["items"]);
    let decision = json!({"op":"connect_decide","group_id":g,"request_id":id,"approve":true,
        "owner_authorized":true,"version":1});
    ensure!(command(port, &b, write_op(decision.clone())).await?["op"] == "error");
    let offered = matrix.verify(&c, decision).await?;
    let mut query = check();
    query["locale"] = json!("zh-CN");
    let zh = command(port, &a, query).await?;
    assert_eq!(zh["message"], "已同意按姓名邀请，等待发起方提交。");
    assert_eq!(zh["method"], "name");
    assert_eq!(zh["next_tool"], "connection.list");
    ensure!(
        offered["official_status"] == "unverified"
            && offered["next_tool"] == "connection.list"
            && offered.get("retrieve_with").is_none()
    );
    for (dir, side) in [(&a, "initiator"), (&c, "recipient")] {
        let state = command(port, dir, check()).await?;
        ensure!(
            state["side"] == side
                && state["method"] == "name"
                && state["status"] == "official"
                && state["official_status"] == "unverified"
                && state["handoff_closed"] == false
        );
        ensure!(command(port, dir, link()).await?["op"] == "error");
    }
    let report = |version: &Value, peer: &Value, conn: &str| {
        json!({"op":"connect_report","group_id":g,
        "request_id":id,"version":version,"official_state":"connected","identity_verified":true,
        "peer_muse_id":peer,"official_connection_id":conn,"owner_authorized":true})
    };
    // Leaving ends the ability to initiate a new exchange through this grant.
    // Reports on an independently established official connection remain valid.
    matrix
        .verify(&c, json!({"op":"leave","group_id":g,"epoch":epoch}))
        .await?;
    matrix.verify(&c, join()).await?;
    let recovered = command(port, &c, check()).await?;
    ensure!(recovered["handoff_closed"] == true && recovered["version"] != offered["version"]);
    let replay = command(port, &c, sync.clone()).await?;
    let events = replay["events"].as_array().context("events")?;
    ensure!(events.iter().any(|e| e["retired"] == true
        && e.get("event_id").is_none()
        && e.get("group_id").is_none()
        && e.get("subtype").is_none()));
    ensure!(
        events
            .iter()
            .any(|e| e["subtype"] == "member_left" && e["muse_id"] == *cid)
    );
    ensure!(
        events
            .iter()
            .all(|e| e["subtype"] != "member_joined" || e["recipient_epoch"] != *epoch)
    );
    ensure!(
        command(port, &a, write_op(report(&offered["version"], cid, "old"))).await?["op"]
            == "error"
    );
    let single = matrix
        .verify(&a, report(&recovered["version"], cid, "first-side"))
        .await?;
    ensure!(single["official_status"] == "unverified");
    let both = matrix
        .verify(&c, report(&single["version"], aid, "other-side"))
        .await?;
    ensure!(both["official_status"] == "both_reported_connected");
    ensure!(command(port, &a, check()).await?["delivery"] == "acknowledged");
    ensure!(command(port, &a, check()).await?["official_connection_id"] == "first-side");
    ensure!(command(port, &c, check()).await?["official_connection_id"] == "other-side");
    ensure!(command(port, &a, write_op(req)).await?["code"] == "conflict");
    ensure!(
        !command(port, &b, sync)
            .await?
            .to_string()
            .contains(id.as_str().unwrap())
    );
    Ok(())
}
