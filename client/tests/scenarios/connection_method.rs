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
    ensure!(notice["pending_action_ids"] == json!([id]));
    ensure!(command(port, &a, sync.clone()).await?["pending_action_ids"] == json!([]));
    let event = notice["events"]
        .as_array()
        .context("personal events")?
        .iter()
        .find(|event| event["subtype"] == "connect_request" && event["request_id"] == *id)
        .context("missing private handoff notification")?;
    ensure!(event["event_id"].is_string() && event["event_id"] == event["msg_id"]);
    ensure!(event["recipient_epoch"] == *epoch);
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
    ensure!(command(port, &c, sync.clone()).await?["pending_action_ids"] == json!([]));
    let mut query = check();
    query["locale"] = json!("zh-CN");
    let zh = command(port, &a, query).await?;
    assert!(zh["message"].as_str().is_some_and(|m| m.contains("你是发起方") && m.contains("若尚未发出")));
    assert_eq!(zh["method"], "name");
    assert_eq!(zh["next_tool"], "connection.list");
    ensure!(
        offered["official_status"] == "unverified"
            && offered["status"] == "official"
            && offered["peer_muse_id"] == *aid
            && offered["next_tool"] == "connection.list"
            && offered["message"].as_str().is_some_and(|m| m.contains("The initiator"))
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
    let observed = matrix
        .verify(&a, report(&offered["version"], cid, "old-observation"))
        .await?;
    let unknown = matrix
        .verify(
            &a,
            json!({"op":"connect_report","group_id":g,"request_id":id,
                 "version":observed["version"],"official_state":"unknown"}),
        )
        .await?;
    for dir in [&a, &c] {
        let state = command(port, dir, check()).await?;
        ensure!(state["status"] == "official" && state["next_tool"] == "connection.list");
        ensure!(state["official_status"] == "unverified");
        ensure!(state["message"] != offered["message"]);
        if state["side"] == "initiator" {
            ensure!(state["my_report"] == "unknown" && state["message"] == unknown["message"]);
        }
    }
    let peer = matrix
        .verify(&c, report(&unknown["version"], aid, "temp-observation"))
        .await?;
    ensure!(
        peer["official_status"] == "unverified",
        "superseded report counted"
    );
    let pending = matrix
        .verify(
            &c,
            json!({"op":"connect_report","group_id":g,"request_id":id,
                 "version":peer["version"],"official_state":"pending"}),
        )
        .await?;
    ensure!(pending["my_report"] == "pending" && pending["message"] != unknown["message"]);
    // Leaving ends the ability to initiate a new exchange through this grant.
    // Reports on an independently established official connection remain valid.
    matrix
        .verify(&c, json!({"op":"leave","group_id":g,"epoch":epoch}))
        .await?;
    matrix.verify(&c, join()).await?;
    let recovered = command(port, &c, check()).await?;
    ensure!(recovered["handoff_closed"] == true && recovered["version"] != pending["version"]);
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
        command(port, &a, write_op(report(&pending["version"], cid, "old"))).await?["op"]
            == "error"
    );
    let initiator = Daemon::start(a.path())?;
    let recipient = Daemon::start(c.path())?;
    initiator.request(json!({"op":"ping"})).await?;
    recipient.request(json!({"op":"ping"})).await?;
    let single = initiator
        .mcp_receipt(report(&recovered["version"], cid, "first-side"))
        .await?;
    ensure!(single["official_status"] == "unverified");
    ensure!(single.get("requires_official_recheck").is_none());
    let both = recipient
        .mcp_receipt(report(&single["version"], aid, "other-side"))
        .await?;
    ensure!(
        both["status"] == "verified"
            && both["official_status"] == "both_reported_connected"
            && both["requires_official_recheck"] == true
            && both["next_tool"] == "connection.get"
            && both.get("official_connection_id").is_none()
    );
    let verified = command(port, &a, check()).await?;
    ensure!(verified["delivery"] == "acknowledged");
    ensure!(verified["official_connection_id"] == "first-side");
    ensure!(verified["next_tool"] == "connection.get");
    ensure!(command(port, &c, check()).await?["official_connection_id"] == "other-side");
    ensure!(command(port, &c, check()).await?["requires_official_recheck"] == true);
    ensure!(command(port, &a, write_op(req)).await?["code"] == "conflict");
    ensure!(
        !command(port, &b, sync)
            .await?
            .to_string()
            .contains(id.as_str().unwrap())
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn private_link_closes_on_decline_cancellation_or_membership_end() -> Result<()> {
    let port = local_port()?;
    let mut matrix = WriteMatrix {
        port,
        covered: Default::default(),
    };
    let a = register(port, "", "A").await?;
    let c = register(port, "", "C").await?;
    let created = matrix
        .verify(
            &a,
            json!({"op":"create","group_name":"Links",
        "is_public":true,"join_mode":"open"}),
        )
        .await?;
    let g = &created["group_id"];
    let join = || json!({"op":"join","group_id":g,"confirmed":true});
    matrix.verify(&c, join()).await?;
    let current = command(port, &c, json!({"op":"groups"})).await?;
    let epoch = &current["groups"][0]["epoch"];
    let url = "https://official.invalid/pair/mock";
    let ask = || {
        json!({"op":"connect_request","group_id":g,"target_muse_id":current["muse_id"],
        "target_epoch":epoch,"owner_authorized":true,"official_link":url})
    };
    for end in ["cancelled", "declined", "left"] {
        let opened = matrix.verify(&a, ask()).await?;
        let id = &opened["request_id"];
        let link = || json!({"op":"connect_link","group_id":g,"request_id":id});
        let status = || json!({"op":"connect_status","group_id":g,"request_id":id});
        let fresh = command(port, &c, json!({"op":"sync","after":0})).await?;
        ensure!(fresh["pending_action_ids"] == json!([id]));
        let seq = fresh["events"]
            .as_array()
            .context("personal events")?
            .iter()
            .find(|ev| ev["subtype"] == "connect_request" && ev["request_id"] == *id)
            .context("missing pending prompt")?["seq"]
            .clone();
        let decision = |yes: bool| {
            json!({"op":"connect_decide","group_id":g,"request_id":id,
            "owner_authorized":true,"approve":yes,"version":opened["version"]})
        };
        ensure!(command(port, &c, link()).await?["op"] == "error");
        if end == "cancelled" {
            matrix
                .verify(
                    &a,
                    json!({"op":"connect_cancel","group_id":g,"request_id":id,
                "version":opened["version"]}),
                )
                .await?;
        } else {
            matrix.verify(&c, decision(end == "left")).await?;
        }
        if end == "left" {
            ensure!(command(port, &c, link()).await?["official_link"] == url);
            ensure!(command(port, &a, link()).await?["op"] == "error");
            matrix
                .verify(&c, json!({"op":"leave","group_id":g,"epoch":epoch}))
                .await?;
            ensure!(command(port, &c, link()).await?["op"] == "error");
            matrix.verify(&c, join()).await?;
            let state = command(port, &c, status()).await?;
            ensure!(state["handoff_closed"] == true && state["official_status"] == "unverified");
            ensure!(state.get("next_tool").is_none() && state.get("retrieve_with").is_none());
        } else {
            ensure!(command(port, &c, status()).await?["status"] == end);
        }
        ensure!(command(port, &c, write_op(decision(true))).await?["op"] == "error");
        ensure!(command(port, &c, link()).await?["op"] == "error");
        let retired = command(port, &c, json!({"op":"sync","after":0})).await?;
        ensure!(retired["pending_action_ids"] == json!([]));
        ensure!(
            retired["events"]
                .as_array()
                .context("personal events")?
                .iter()
                .any(|ev| ev == &json!({"seq":seq,"acked":true,"retired":true}))
        );
        ensure!(command(port, &a, status()).await?["delivery"] == "retired");
        for dir in [&a, &c] {
            for query in [
                status(),
                json!({"op":"pending"}),
                json!({"op":"sync","after":0}),
            ] {
                ensure!(!command(port, dir, query).await?.to_string().contains(url));
            }
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn private_handoff_withdraws_inflight_prompt_and_preserves_cancellation() -> Result<()> {
    let port = local_port()?;
    let mut matrix = WriteMatrix {
        port,
        covered: Default::default(),
    };
    let a = register(port, "", "Initiator").await?;
    let group = matrix
        .verify(
            &a,
            json!({"op":"create","group_name":"Withdrawal",
        "is_public":true,"join_mode":"open"}),
        )
        .await?;
    let g = group["group_id"].as_str().context("group")?;
    let c = register(port, g, "Recipient").await?;
    let recipient = Daemon::start(c.path())?;
    let me = recipient.request(json!({"op":"groups"})).await?;
    let ask = || {
        json!({"op":"connect_request","group_id":g,"method":"name",
        "target_muse_id":me["muse_id"],"target_epoch":me["groups"][0]["epoch"],
        "owner_authorized":true,"target_confirmed":true})
    };
    let first = matrix.verify(&a, ask()).await?;
    let id = &first["request_id"];
    let sync = json!({"op":"sync"});
    recipient.request(sync.clone()).await?;
    let pull = json!({"op":"pull","limit":50,"personal_only":true,"with_receipt":true});
    let batch = recipient.cli_request(pull.clone()).await?;
    let prompt = batch["messages"]
        .as_array()
        .context("first batch")?
        .iter()
        .find(|ev| ev["subtype"] == "connect_request" && ev["request_id"] == *id)
        .context("missing initial private prompt")?;
    ensure!(batch["receipt"].is_string());
    matrix
        .verify(
            &a,
            json!({"op":"connect_cancel","group_id":g,"request_id":id,
        "version":first["version"]}),
        )
        .await?;
    let replacement = matrix.verify(&a, ask()).await?;
    ensure!(replacement["request_id"] != *id);
    // The original request is behind the daemon's current cursor. Retire it
    // by stable request ID without dropping the new prompt or the result.
    recipient.request(sync).await?;
    ensure!(mcp_ack(&recipient.1, &prompt["msg_id"], &batch["receipt"]).await?["count"] == 0);
    let now = recipient.cli_request(pull).await?;
    let events = now["messages"].as_array().context("second batch")?;
    ensure!(events.iter().any(|ev| ev["subtype"] == "connect_result"
        && ev["request_id"] == *id
        && ev["status"] == "cancelled"));
    ensure!(
        events.iter().any(|ev| ev["subtype"] == "connect_request"
            && ev["request_id"] == replacement["request_id"])
    );
    ensure!(events.iter().all(|ev| ev["msg_id"] != prompt["msg_id"]));
    ensure!(
        command(
            port,
            &a,
            json!({"op":"connect_status","group_id":g,"request_id":id})
        )
        .await?["delivery"]
            == "retired"
    );
    Ok(())
}
