// Included by local_cloudflare.rs. Use real D1, Room and signed requests.
// Never print invitation material (including on failed assertions).
async fn admission_write(port: u16, dir: &TempDir, body: Value) -> Result<Value> {
    let op = body["op"].clone();
    let response = command(port, dir, write_op(body)).await?;
    ensure!(response["op"] == op, "{} returned {}", op, response["op"]);
    Ok(response)
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn v2_invites_follow_all_four_group_policies() -> Result<()> {
    let port = local_port()?;
    let owner = register(port, "", "Owner").await?;
    let target = register(port, "", "Target").await?;
    let recipient = register(port, "", "Recipient").await?;
    let applicant = register(port, "", "Applicant").await?;
    let target_id = command(port, &target, json!({"op":"groups"})).await?["muse_id"].clone();
    let mut numbers = std::collections::BTreeSet::new();
    for public in [false, true] {
        for mode in ["open", "approval"] {
            let approval = mode == "approval";
            let group = admission_write(
                port,
                &owner,
                json!({"op":"create","group_name":"Weekend",
                    "is_public":public,"join_mode":mode}),
            )
            .await?;
            let gid = &group["group_id"];
            let number = group_number(&group)?;
            assert!(numbers.insert(number.to_owned()));
            assert_eq!(group["is_public"], u8::from(public));
            assert_eq!(group["join_mode"], mode);
            if !public {
                for path in [json!({"group_number":number}), json!({"group_id":gid})] {
                    let mut join = path.clone();
                    join["op"] = json!("join");
                    join["confirmed"] = json!(true);
                    let mut apply = path;
                    apply["op"] = json!("apply");
                    for req in [join, apply] {
                        assert_eq!(
                            command(port, &recipient, write_op(req)).await?["op"],
                            "error"
                        );
                    }
                }
            }

            for (guest, op, directed) in [
                (&target, "invite_accept", true),
                (&recipient, "invite_accept", false),
                (&applicant, "apply", false),
            ] {
                let mut issue = json!({"op":"invite_create","group_id":gid});
                if directed {
                    issue["target_muse_id"] = target_id.clone();
                }
                let invite = admission_write(port, &owner, issue).await?;
                assert_eq!(invite["approval_required"], approval);
                let text = invite["text"].as_str().context("invitation text")?;
                assert_eq!(text.contains("group owner approves"), approval);
                assert_eq!(text.contains("join by accepting"), !approval);
                let mut req = json!({"op":"invite_preview"});
                if directed {
                    req["invite_id"] = invite["invite_id"].clone();
                } else {
                    req["code"] = invite["code"].clone();
                }
                let preview = command(port, guest, req.clone()).await?;
                assert_eq!(preview["join_mode"], mode);
                assert_eq!(preview["approval_required"], approval);
                if !public {
                    assert!(preview.get("group_number").is_none());
                }
                req["op"] = json!(op);
                req["group_id"] = gid.clone();
                let result = admission_write(port, guest, req).await?;
                assert_eq!(
                    result["status"],
                    if approval { "pending" } else { "joined" }
                );
                let snapshot = command(port, guest, json!({"op":"groups"})).await?;
                let entry = snapshot["groups"]
                    .as_array()
                    .context("memberships")?
                    .iter()
                    .find(|g| g["group_id"] == *gid);
                if approval {
                    assert!(entry.is_none() && result["application_id"].is_string());
                } else {
                    assert_eq!(entry.context("membership")?["group_number"], number);
                }
            }
            if approval {
                // A policy change retires requests, without silently admitting applicants.
                admission_write(
                    port,
                    &owner,
                    json!({"op":"update","group_id":gid,
                    "version":group["version"],"join_mode":"open"}),
                )
                .await?;
                let pending = command(port, &owner, json!({"op":"pending"})).await?;
                let items = pending["items"].as_array().context("owner pending")?;
                assert!(items.iter().all(|i| i["kind"] != "application"));
                let active = items
                    .iter()
                    .find(|i| i["group_id"] == *gid && i["target_muse_id"] == target_id)
                    .context("active targeted invitation")?;
                let preview = command(
                    port,
                    &target,
                    json!({"op":"invite_preview","invite_id":active["invite_id"]}),
                )
                .await?;
                assert_eq!(preview["approval_required"], false);
                let groups = command(port, &applicant, json!({"op":"groups"})).await?;
                assert!(
                    groups["groups"]
                        .as_array()
                        .context("memberships")?
                        .iter()
                        .all(|g| g["group_id"] != *gid)
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn v2_invite_target_offline_replay_and_member_permissions() -> Result<()> {
    let port = local_port()?;
    let a = register(port, "", "A").await?;
    let b = register(port, "", "同名").await?;
    let c = register(port, "", "同名").await?;
    let a0 = command(port, &a, json!({"op":"groups"})).await?;
    let b0 = command(port, &b, json!({"op":"groups"})).await?;
    let c0 = command(port, &c, json!({"op":"groups"})).await?;
    assert!(a0["groups"] == json!([]) && b0["groups"] == json!([]));
    assert_ne!(b0["muse_id"], c0["muse_id"]);
    let group = admission_write(
        port,
        &a,
        json!({"op":"create","group_name":"定向试验","join_mode":"open"}),
    )
    .await?;
    let gid = &group["group_id"];
    let request =
        write_op(json!({"op":"invite_create","group_id":gid,"target_muse_id":b0["muse_id"]}));
    let mut changed = request.clone();
    changed["target_muse_id"] = c0["muse_id"].clone();
    let tampered = signed(port, &a, &request)?
        .body(serde_json::to_vec(&changed)?)
        .send()
        .await?;
    assert_eq!(tampered.status(), reqwest::StatusCode::UNAUTHORIZED);
    let first = signed(port, &a, &request)?;
    let invite = first
        .try_clone()
        .context("cannot replay fixture")?
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert!(invite["status"] == "active" && invite["code"].is_string());
    assert_eq!(first.send().await?.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(invite["channel"], "owner");
    let english = invite["text"].as_str().context("targeted invitation")?;
    assert!(!english.contains("SKILL"));
    assert!(
        ["定向试验", "invited your Muse", "UTC", "accepting"]
            .iter()
            .all(|s| english.contains(s))
    );
    let mut localized = request.clone();
    localized["locale"] = json!("zh-Hans");
    let retry = signed(port, &a, &localized)?
        .header("Accept-Language", "en")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(retry.headers()["Content-Language"], "zh-CN");
    let mut translated = retry.json::<Value>().await?;
    let cached = command(port, &a, request).await?;
    assert!(
        translated["next"]
            .as_str()
            .is_some_and(|s| s.contains("短码"))
    );
    assert!(
        cached["next"]
            .as_str()
            .is_some_and(|s| s.contains("original code"))
    );
    translated["next"] = cached["next"].clone();
    assert!(translated == cached);
    assert_eq!(cached["invite_id"], invite["invite_id"]);
    assert!(invite["issuance_id"].is_string() && cached["issuance_id"] == invite["issuance_id"]);
    assert!(
        ["code", "text", "link"]
            .iter()
            .all(|k| cached.get(k).is_none())
    );
    assert_eq!(command(port, &a, changed).await?["code"], "id_conflict");
    let sync = command(port, &b, json!({"op":"sync","after":0})).await?;
    let events = sync["events"].as_array().context("personal inbox")?;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert!(event["kind"] == "system" && event["subtype"] == "group_invite");
    assert!(event.get("issuance_id").is_none());
    assert!(event["scope"] == "personal" && event["event_id"] == event["msg_id"]);
    assert!(event["invite_id"] == invite["invite_id"] && event.get("code").is_none());
    admission_write(
        port,
        &b,
        json!({"op":"event_ack","event_ids":[event["event_id"]]}),
    )
    .await?;
    let pending = command(port, &b, json!({"op":"pending"})).await?;
    assert_eq!(pending["items"][0]["invite_id"], invite["invite_id"]);
    assert_eq!(
        command(port, &b, json!({"op":"groups"})).await?["groups"],
        json!([])
    );
    let copied = json!({"op":"invite_accept","group_id":gid,"code":invite["link"]});
    assert_eq!(
        command(port, &c, write_op(copied.clone())).await?["op"],
        "error"
    );
    assert_eq!(
        command(
            port,
            &c,
            json!({"op":"invite_preview","code":invite["code"]})
        )
        .await?["op"],
        "error"
    );
    let preview = command(
        port,
        &b,
        json!({"op":"invite_preview","invite_id":invite["invite_id"]}),
    )
    .await?;
    assert!(preview["target_muse_id"] == b0["muse_id"] && preview["approval_required"] == false);
    assert_eq!(preview["history_mode"], "since");
    let to_b = || json!({"op":"invite_create","group_id":gid,"target_muse_id":b0["muse_id"]});
    let unused = admission_write(port, &a, to_b()).await?;
    let accept =
        write_op(json!({"op":"invite_accept","group_id":gid,"invite_id":invite["invite_id"]}));
    let accepted = command(port, &b, accept.clone()).await?;
    assert_eq!(accepted["status"], "joined");
    assert_eq!(command(port, &b, accept).await?, accepted);
    assert_eq!(command(port, &b, write_op(copied)).await?["op"], "error");
    let inbox = command(port, &b, json!({"op":"sync","after":0})).await?;
    assert_eq!(inbox["groups"].as_array().context("groups")?.len(), 1);
    assert!(inbox["events"][0]["acked"] == true && inbox["events"][0].get("invite_id").is_none());
    let ask = json!({"op":"invite_create","group_id":gid,"target_muse_id":c0["muse_id"]});

    // Closing a membership invalidates both directions. Rejoining as the
    // same Muse must not revive an old grant, a review or an application.
    admission_write(
        port,
        &a,
        json!({"op":"update","group_id":gid,"version":group["version"],"join_mode":"approval"}),
    )
    .await?;
    let old = admission_write(port, &b, ask.clone()).await?;
    let review = |item: &Value| {
        json!({"op":"invite_decide","group_id":gid,
        "invite_id":item["invite_id"],"approve":true,"version":item["version"]})
    };
    admission_write(port, &a, review(&old)).await?;
    let old_apply = admission_write(
        port,
        &c,
        json!({"op":"apply","group_id":gid,
        "invite_id":old["invite_id"]}),
    )
    .await?;
    assert_eq!(old_apply["status"], "pending");
    let unapproved = admission_write(port, &b, ask.clone()).await?;
    let epoch = &inbox["groups"][0]["epoch"];
    admission_write(port, &b, json!({"op":"leave","group_id":gid,"epoch":epoch})).await?;
    let accept_id =
        |item: &Value| json!({"op":"invite_accept","group_id":gid,"invite_id":item["invite_id"]});
    assert_eq!(
        command(port, &b, write_op(accept_id(&unused))).await?["code"],
        "invite_revoked"
    );
    let renewed = admission_write(port, &a, to_b()).await?;
    let rejoin = admission_write(port, &b, accept_id(&renewed)).await?;
    assert_eq!(rejoin["status"], "pending");
    admission_write(
        port,
        &a,
        json!({"op":"application_decide","group_id":gid,"application_id":rejoin["application_id"],
            "version":rejoin["version"],"approve":true}),
    )
    .await?;
    assert_ne!(
        command(port, &b, json!({"op":"groups"})).await?["groups"][0]["epoch"],
        *epoch
    );
    assert_eq!(
        command(port, &a, write_op(review(&unapproved))).await?["op"],
        "error"
    );
    assert_eq!(
        command(port, &c, write_op(accept_id(&old))).await?["code"],
        "invite_revoked"
    );
    assert_eq!(command(port,&a,write_op(json!({"op":"application_decide","group_id":gid,
        "application_id":old_apply["application_id"],"version":old_apply["version"],"approve":true}))).await?["op"],"error");
    let closed = command(port, &c, json!({"op":"sync"})).await?;
    assert!(
        closed["events"]
            .as_array()
            .context("applicant inbox")?
            .iter()
            .any(|e| e["subtype"] == "application_result"
                && e["application_id"] == old_apply["application_id"]
                && e["status"] == "invalid")
    );

    let mut direct = ask.clone();
    direct["channel"] = json!("official");
    let proposed = admission_write(port, &b, direct).await?;
    assert!(
        proposed["status"] == "pending"
            && proposed["channel"] == "official"
            && ["code", "link", "text", "delivery", "issuance_id"]
                .iter()
                .all(|k| proposed.get(k).is_none())
    );
    assert!(command(port, &c, json!({"op":"pending"})).await?["items"] == json!([]));
    let approve = json!({"op":"invite_decide","group_id":gid,"invite_id":proposed["invite_id"],"approve":true,"version":1});
    assert_eq!(
        command(port, &b, write_op(approve.clone())).await?["op"],
        "error"
    );
    let issued = admission_write(port, &a, approve.clone()).await?;
    assert!(issued["status"] == "active" && issued.get("code").is_none());
    assert_eq!(command(port, &a, write_op(approve)).await?["op"], "error");
    let forward=admission_write(port,&b,json!({"op":"invite_reissue","group_id":gid,"invite_id":issued["invite_id"],"version":issued["version"],"channel":"official"})).await?;
    assert!(
        forward["code"].is_string()
            && forward["channel"] == "official"
            && forward["delivery"] == "generated"
    );
    let text = forward["text"].as_str().context("direct invitation")?;
    assert!(
        text.contains("invited you to join")
            && !text.contains("SKILL")
            && !text.contains("your Muse")
    );
    let recipient = command(port, &c, json!({"op":"sync"})).await?;
    let notice = recipient["events"]
        .as_array()
        .context("target inbox")?
        .iter()
        .find(|item| item["subtype"] == "group_invite" && item["invite_id"] == issued["invite_id"])
        .context("target notice")?;
    assert!(
        [
            "channel",
            "include_install",
            "code",
            "text",
            "link",
            "issuance_id"
        ]
        .iter()
        .all(|k| notice.get(k).is_none())
    );
    // A block is global for the recipient/sender pair. Race it against
    // approval in a different Room. Either ordering must end in revocation.
    let other = admission_write(
        port,
        &a,
        json!({"op":"create","group_name":"跨群审批","join_mode":"open"}),
    )
    .await?;
    let gid2 = &other["group_id"];
    let welcome = admission_write(
        port,
        &a,
        json!({"op":"invite_create","group_id":gid2,"target_muse_id":b0["muse_id"]}),
    )
    .await?;
    admission_write(
        port,
        &b,
        json!({"op":"invite_accept","group_id":gid2,"invite_id":welcome["invite_id"]}),
    )
    .await?;
    let cross = admission_write(
        port,
        &b,
        json!({"op":"invite_create","group_id":gid2,"target_muse_id":c0["muse_id"]}),
    )
    .await?;
    let mut other_review = review(&cross);
    other_review["group_id"] = gid2.clone();
    let block_request = write_op(
        json!({"op":"invite_block","group_id":gid,"invite_id":issued["invite_id"],"version":forward["version"]}),
    );
    let (block, decision) = tokio::try_join!(
        command(port, &c, block_request.clone()),
        command(port, &a, write_op(other_review))
    )?;
    assert_eq!(block["status"], "declined");
    assert_eq!(command(port, &c, block_request).await?, block);
    assert!(decision["op"] == "error" || decision["status"] == "active");
    let outcome = command(
        port,
        &b,
        json!({"op":"invite_preview","invite_id":cross["invite_id"]}),
    )
    .await?;
    assert_eq!(outcome["status"], "revoked");
    assert_eq!(
        command(port, &c, json!({"op":"pending"})).await?["items"],
        json!([])
    );
    assert_eq!(command(port, &b, write_op(ask)).await?["op"], "error");
    assert_eq!(
        command(
            port,
            &c,
            write_op(json!({"op":"invite_accept","group_id":gid,"code":forward["code"]}))
        )
        .await?["op"],
        "error"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn v2_invite_forward_preview_decisions_and_one_place() -> Result<()> {
    let port = local_port()?;
    let a = register(port, "", "发起方").await?;
    let b = register(port, "", "同名").await?;
    let c = register(port, "", "同名").await?;
    let group = admission_write(port, &a, json!({"op":"create","group_name":"周末出行"})).await?;
    let gid = &group["group_id"];
    let create = json!({"op":"invite_create","group_id":gid});
    let request = write_op(create.clone());
    let response = signed(port, &a, &request)?
        .header("Accept-Language", "fr, en;q=0.3, zh-CN;q=0.9")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(response.headers()["Content-Language"], "zh-CN");
    let i = response.json::<Value>().await?;
    assert_eq!(i["op"], "invite_create");
    let code = i["code"].as_str().context("new code")?;
    let link = i["link"].as_str().context("new link")?;
    let text = i["text"].as_str().context("forwardable text")?;
    assert!(
        ["发起方", "周末出行", code, link, "北京时间", "群主批准"]
            .iter()
            .all(|s| text.contains(s))
    );
    assert!(i["delivery"] == "generated" && link == format!("http://127.0.0.1:{port}/join#{code}"));
    for _ in 0..2 {
        let html = http()?
            .get(format!("http://127.0.0.1:{port}/join"))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert!(html.contains("MuseLink") && !html.contains(code) && !html.contains("周末出行"));
    }
    let preview = command(port, &b, json!({"op":"invite_preview","code":link})).await?;
    let via_code = command(port, &b, json!({"op":"invite_preview","code":code})).await?;
    assert!(
        preview == via_code && preview["approval_required"] == true && preview["group_id"] == *gid
    );
    assert_eq!(
        command(
            port,
            &b,
            json!({"op":"invite_preview","code":format!("https://example.invalid/join#{code}")})
        )
        .await?["op"],
        "error"
    );
    assert_eq!(
        command(port, &b, json!({"op":"pending"})).await?["items"],
        json!([])
    );
    // 0.2.0 reports omit the issuance ID. All three refer to the only code.
    let mark = |status: &str, version: i64| json!({"op":"invite_delivery","group_id":gid,"invite_id":i["invite_id"],"channel":"owner","status":status,"version":version});
    for (version, status) in [(1, "failed"), (2, "queued"), (3, "delivered")] {
        let receipt = admission_write(port, &a, mark(status, version)).await?;
        assert!(receipt["delivery"] == status && receipt["status"] == "active");
    }
    assert_eq!(
        command(port, &a, write_op(mark("failed", 1))).await?["op"],
        "error"
    );
    assert_eq!(
        command(
            port,
            &b,
            write_op(json!({"op":"invite_accept","group_id":gid,"invite_id":i["invite_id"]}))
        )
        .await?["op"],
        "error"
    );
    let apply = |token: &str| json!({"op":"apply","group_id":gid,"code":token,"reason":"参加徒步"});
    let decide = |app: &Value, yes: bool| {
        write_op(
            json!({"op":"application_decide","group_id":gid,"application_id":app["application_id"],"approve":yes,"version":app["version"]}),
        )
    };
    let first = admission_write(port, &b, apply(code)).await?;
    assert_eq!(first["status"], "pending");
    assert_eq!(
        admission_write(port, &b, apply(link)).await?["application_id"],
        first["application_id"]
    );
    let pending = command(port, &a, json!({"op":"pending"})).await?;
    let application = pending["items"]
        .as_array()
        .context("owner pending")?
        .iter()
        .find(|r| r["application_id"] == first["application_id"])
        .context("missing applicant")?;
    assert!(
        application["applicant_id"].is_string()
            && application["muse_name"] == "同名"
            && application["reason"] == "参加徒步"
            && application["inviter_id"].is_string()
    );
    assert_eq!(
        command(port, &c, decide(&first, true)).await?["op"],
        "error"
    );
    assert_eq!(
        command(port, &a, decide(&first, false)).await?["status"],
        "rejected"
    );
    assert_eq!(
        command(port, &a, decide(&first, true)).await?["op"],
        "error"
    );
    let second = admission_write(port, &b, apply(code)).await?;
    assert_ne!(first["application_id"], second["application_id"]);
    let cancel = json!({"op":"application_cancel","group_id":gid,"application_id":second["application_id"],"version":second["version"]});
    assert_eq!(
        admission_write(port, &b, cancel).await?["status"],
        "cancelled"
    );
    assert_eq!(
        command(port, &a, decide(&second, true)).await?["op"],
        "error"
    );
    let b_app = admission_write(port, &b, apply(code)).await?;
    let c_app = admission_write(
        port,
        &c,
        json!({"op":"invite_accept","group_id":gid,"code":link}),
    )
    .await?;
    assert!(b_app["status"] == "pending" && c_app["status"] == "pending");
    let left = decide(&b_app, true);
    let right = decide(&c_app, true);
    let (br, cr) = tokio::try_join!(
        command(port, &a, left.clone()),
        command(port, &a, right.clone())
    )?;
    assert!(
        (br["status"] == "joined" && cr["op"] == "error")
            || (cr["status"] == "joined" && br["op"] == "error")
    );
    let (winning, won) = if br["status"] == "joined" {
        (left, br)
    } else {
        (right, cr)
    };
    assert_eq!(command(port, &a, winning).await?, won);
    let bg = command(port, &b, json!({"op":"groups"})).await?;
    let cg = command(port, &c, json!({"op":"groups"})).await?;
    assert_eq!(
        bg["groups"].as_array().unwrap().len() + cg["groups"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        command(port, &c, write_op(apply(code))).await?["op"],
        "error"
    );
    let audit = command(port, &a, json!({"op":"invite_audit","group_id":gid})).await?;
    assert_eq!(
        audit["entries"]
            .as_array()
            .context("audit")?
            .iter()
            .filter(|x| x["result"] == "joined")
            .count(),
        1
    );
    assert!(!audit.to_string().contains(code));
    assert_eq!(
        command(port, &b, json!({"op":"invite_audit","group_id":gid})).await?["op"],
        "error"
    );
    let loser = if bg["groups"] == json!([]) { &b } else { &c };
    let fresh = admission_write(port, &a, create).await?;
    let to_revoke = admission_write(port, loser, apply(fresh["code"].as_str().unwrap())).await?;
    admission_write(
        port,
        &a,
        json!({"op":"invite_revoke","group_id":gid,"invite_id":fresh["invite_id"],"version":1}),
    )
    .await?;
    assert_eq!(
        command(port, &a, decide(&to_revoke, true)).await?["op"],
        "error"
    );
    assert_eq!(
        command(
            port,
            loser,
            json!({"op":"invite_preview","code":fresh["code"]})
        )
        .await?["op"],
        "error"
    );
    let sender = Daemon::start(a.path())?;
    sender.request(json!({"op":"ping"})).await?;
    let expiring = admission_write(
        port,
        &a,
        json!({"op":"invite_create","group_id":gid,"ttl_seconds":2}),
    )
    .await?;
    let report = |status: &str, version: &Value| {
        json!({"op":"invite_delivery","group_id":gid,"invite_id":expiring["invite_id"],
            "issuance_id":expiring["issuance_id"],"channel":"owner","status":status,"version":version})
    };
    let queued = sender
        .mcp_receipt(report("queued", &expiring["version"]))
        .await?;
    assert_eq!(queued["delivery"], "queued");
    sleep(Duration::from_secs(3)).await;
    let inspect = || json!({"op":"invite_preview","invite_id":expiring["invite_id"]});
    let before = sender.request(inspect()).await?;
    assert!(before["status"] == "expired" && before["version"] == queued["version"]);
    let late = sender
        .mcp_receipt(report("delivered", &before["version"]))
        .await?;
    assert!(late["status"] == "expired" && late["delivery"] == "delivered");
    let after = sender.request(inspect()).await?;
    assert!(
        after["status"] == late["status"]
            && after["version"] == late["version"]
            && after["owner_delivery"] == late["delivery"]
            && after["issuance_id"] == expiring["issuance_id"]
    );
    assert_eq!(
        command(
            port,
            loser,
            write_op(apply(expiring["code"].as_str().unwrap()))
        )
        .await?["code"],
        "invite_expired"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn v2_invite_public_approval_and_late_delivery() -> Result<()> {
    let port = local_port()?;
    let a = register(port, "", "群主").await?;
    let b = register(port, "", "申请者").await?;
    let c = register(port, "", "申请者").await?;
    let b_id = command(port, &b, json!({"op":"groups"})).await?["muse_id"].clone();
    let group = admission_write(port, &a, json!({"op":"create","group_name":"审批试验"})).await?;
    let gid = &group["group_id"];
    let public_apply = || write_op(json!({"op":"apply","group_id":gid,"reason":"测试申请"}));
    assert_eq!(command(port, &c, public_apply()).await?["op"], "error");
    admission_write(
        port,
        &a,
        json!({"op":"update","group_id":gid,
        "version":group["version"],"is_public":true,"join_mode":"approval"}),
    )
    .await?;
    assert_eq!(
        command(
            port,
            &c,
            write_op(json!({"op":"join","group_id":gid,"confirmed":true}))
        )
        .await?["op"],
        "error"
    );
    let submitted = command(port, &c, public_apply()).await?;
    assert!(submitted["status"] == "pending" && submitted["invite_id"].is_null());
    let invitation = admission_write(
        port,
        &a,
        json!({"op":"invite_create","group_id":gid,"target_muse_id":b_id}),
    )
    .await?;
    let iid = &invitation["invite_id"];
    let reporting = |status: &str, version: &Value| {
        json!({"op":"invite_delivery","group_id":gid,"invite_id":iid,
        "issuance_id":invitation["issuance_id"],"channel":"official","status":status,"version":version})
    };
    let queued = admission_write(port, &a, reporting("queued", &invitation["version"])).await?;
    assert_eq!(queued["delivery"], "queued");
    let targeted = admission_write(
        port,
        &b,
        json!({"op":"invite_accept","group_id":gid,"invite_id":iid}),
    )
    .await?;
    assert!(targeted["status"] == "pending" && targeted["invite_id"] == *iid);
    assert_eq!(
        command(port, &b, json!({"op":"groups"})).await?["groups"],
        json!([])
    );
    for request in [&targeted, &submitted] {
        let approved=admission_write(port,&a,json!({"op":"application_decide","group_id":gid,
            "version":request["version"],"application_id":request["application_id"],"approve":true})).await?;
        assert_eq!(approved["status"], "joined");
    }
    assert_eq!(
        command(
            port,
            &a,
            write_op(reporting("delivered", &queued["version"]))
        )
        .await?["op"],
        "error"
    );
    let reconcile = || json!({"op":"invite_preview","invite_id":iid});
    let current = command(port, &a, reconcile()).await?;
    assert!(
        current["status"] == "used"
            && current["official_delivery"] == "queued"
            && current["issuance_id"] == invitation["issuance_id"]
            && current.get("code").is_none()
    );
    let late = admission_write(port, &a, reporting("delivered", &current["version"])).await?;
    assert!(late["status"] == "used" && late["delivery"] == "delivered");
    assert_eq!(
        command(port, &a, reconcile()).await?["official_delivery"],
        "delivered"
    );
    assert_eq!(command(port, &b, reconcile()).await?["code"], "invite_used");
    assert_eq!(
        command(port, &c, reconcile()).await?["code"],
        "invalid_invite"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn v2_invite_delivery_tracks_the_text_sent_before_refresh() -> Result<()> {
    let port = local_port()?;
    let a = register(port, "", "Sender").await?;
    let b = register(port, "", "Recipient").await?;
    let group = admission_write(port, &a, json!({"op":"create","group_name":"Delivery"})).await?;
    let g = &group["group_id"];
    // An official contact may have no MuseLink ID yet. The generated
    // invitation still requires a membership decision by the group owner.
    let mut create = write_op(
        json!({"op":"invite_create","group_id":g,"channel":"official","include_install":true}),
    );
    let first = command(port, &a, create.clone()).await?;
    assert!(
        first["channel"] == "official"
            && first["delivery"] == "generated"
            && first["target_muse_id"].is_null()
    );
    let text = first["text"]
        .as_str()
        .context("direct installation invitation")?;
    let guide = format!("http://127.0.0.1:{port}/SKILL.md");
    assert!(
        [
            "Sender",
            "Delivery",
            "invited you to join",
            "group owner",
            guide.as_str(),
            first["code"].as_str().context("code")?,
            first["link"].as_str().context("group link")?
        ]
        .iter()
        .all(|part| text.contains(part))
    );
    assert_eq!(
        command(port, &b, json!({"op":"pending"})).await?["items"],
        json!([])
    );
    let cached = command(port, &a, create.clone()).await?;
    assert!(
        cached["channel"] == "official"
            && cached["issuance_id"] == first["issuance_id"]
            && ["code", "link", "text"]
                .iter()
                .all(|k| cached.get(k).is_none())
    );
    create["include_install"] = json!(false);
    assert_eq!(command(port, &a, create).await?["code"], "id_conflict");
    let invite = &first["invite_id"];
    let inspect = || json!({"op":"invite_preview","invite_id":invite});
    let report = |issue: &Value, version: &Value, channel: &str, status: &str| {
        json!({"op":"invite_delivery","group_id":g,"invite_id":invite,"issuance_id":issue,
            "version":version,"channel":channel,"status":status})
    };
    let original = &first["issuance_id"];
    let queued = admission_write(
        port,
        &a,
        report(original, &first["version"], "official", "queued"),
    )
    .await?;
    let mut reissue = write_op(json!({"op":"invite_reissue","group_id":g,
        "invite_id":invite,"version":queued["version"],"locale":"zh-CN",
        "channel":"owner","include_install":true}));
    assert_eq!(
        command(port, &a, reissue.clone()).await?["code"],
        "invalid_include_install"
    );
    reissue["channel"] = json!("official");
    let second = command(port, &a, reissue.clone()).await?;
    assert!(second["channel"] == "official" && second["delivery"] == "generated");
    let guide = format!("http://127.0.0.1:{port}/SKILL.zh-CN.md");
    let text = second["text"]
        .as_str()
        .context("Chinese installation invitation")?;
    assert!(
        [
            "邀请你加入",
            "安装后",
            guide.as_str(),
            "群主批准",
            "北京时间"
        ]
        .iter()
        .all(|part| text.contains(part))
    );
    let retry = command(port, &a, reissue).await?;
    assert!(
        retry["channel"] == "official"
            && retry["issuance_id"] == second["issuance_id"]
            && ["code", "link", "text"]
                .iter()
                .all(|k| retry.get(k).is_none())
    );
    let replacement = &second["issuance_id"];
    assert!(original.is_string() && replacement.is_string() && original != replacement);
    let current = command(port, &a, inspect()).await?;
    assert!(
        current["issuance_id"] == *replacement
            && current.get("code_hash").is_none()
            && current["owner_delivery"] == "generated"
            && current["official_delivery"] == "generated"
    );
    let other = command(
        port,
        &b,
        json!({"op":"invite_preview","code":second["code"]}),
    )
    .await?;
    assert!(
        other["op"] == "invite_preview"
            && other["approval_required"] == true
            && other.get("channel").is_none()
            && other.get("issuance_id").is_none()
            && other.get("code_hash").is_none()
    );

    // A delayed receipt must not become valid by refreshing just the version.
    let late = report(original, &current["version"], "official", "delivered");
    let mut legacy = late.clone();
    legacy.as_object_mut().unwrap().remove("issuance_id");
    let empty = report(&Value::Null, &current["version"], "official", "delivered");
    for invalid in [late, legacy, empty] {
        assert_eq!(
            command(port, &a, write_op(invalid)).await?["code"],
            "issuance_mismatch"
        );
    }
    assert!(command(port, &a, inspect()).await? == current);

    // Activity on the other channel only advances the shared version.
    let enqueued = admission_write(
        port,
        &a,
        report(replacement, &current["version"], "official", "queued"),
    )
    .await?;
    admission_write(
        port,
        &a,
        report(replacement, &enqueued["version"], "owner", "delivered"),
    )
    .await?;
    let refreshed = command(port, &a, inspect()).await?;
    assert!(
        refreshed["issuance_id"] == *replacement
            && refreshed["owner_delivery"] == "delivered"
            && refreshed["official_delivery"] == "queued"
    );
    let delivered = admission_write(
        port,
        &a,
        report(replacement, &refreshed["version"], "official", "delivered"),
    )
    .await?;
    assert!(delivered["delivery"] == "delivered" && delivered["issuance_id"] == *replacement);
    let apply = admission_write(
        port,
        &b,
        json!({"op":"invite_accept","group_id":g,"code":second["link"]}),
    )
    .await?;
    assert_eq!(apply["status"], "pending");
    assert_eq!(
        command(port, &b, json!({"op":"groups"})).await?["groups"],
        json!([])
    );
    Ok(())
}
