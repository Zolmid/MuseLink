// Signed write matrix against disposable Wrangler D1 and real Room bindings.
// Never log request bodies or responses. Retry comparisons use redacted data.
struct WriteMatrix {
    port: u16,
    covered: std::collections::BTreeSet<String>,
}

impl WriteMatrix {
    async fn verify(&mut self, dir: &TempDir, body: Value) -> Result<Value> {
        let mut request = write_op(body);
        let op = request["op"]
            .as_str()
            .context("missing test op")?
            .to_owned();
        let signed_request = signed(self.port, dir, &request)?;
        let first = signed_request
            .try_clone()
            .context("fixture cannot be cloned")?
            .send()
            .await?;
        ensure!(
            first.status().is_success(),
            "{op} first HTTP status {}",
            first.status()
        );
        let first = first.json::<Value>().await?;
        ensure!(first["op"] == op, "{op} initial write rejected");
        let replay = signed_request.send().await?;
        ensure!(
            replay.status() == reqwest::StatusCode::FORBIDDEN,
            "{op} reused signed request returned {}",
            replay.status()
        );

        let mut receipt = command(self.port, dir, request.clone()).await?;
        let mut expected = first.clone();
        let issued = matches!(op.as_str(), "invite_create" | "invite_reissue")
            && first["status"] == "active";
        if issued || op == "dissolve_prepare" {
            let fields: &[&str] = if issued {
                &["code", "link", "text"]
            } else {
                &["confirmation"]
            };
            for key in fields {
                let secret = expected
                    .as_object_mut()
                    .context("expected object")?
                    .remove(*key)
                    .context("first issuance missing one-time field")?;
                let secret = secret
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .context("empty one-time field")?;
                ensure!(
                    receipt.get(*key).is_none() && !receipt.to_string().contains(secret),
                    "{op} repeated a one-time field"
                );
            }
            if issued {
                // A retry explains how to rotate a lost code.
                ensure!(receipt["next"].is_string(), "{op} missing reissue guidance");
                receipt.as_object_mut().unwrap().remove("next");
            }
        }
        ensure!(
            receipt == expected,
            "{op} changed its business result after re-signing"
        );
        request["retry_mismatch"] = json!(true);
        let mismatch = command(self.port, dir, request).await?;
        ensure!(
            mismatch["op"] == "error" && mismatch["code"] == "id_conflict",
            "{op} allowed a changed body with an old operation ID"
        );
        self.covered.insert(op);
        Ok(first)
    }
}

#[tokio::test]
#[ignore = "requires disposable local Wrangler D1 and Room"]
async fn v2_all_writes() -> Result<()> {
    let port = local_port()?;
    let mut matrix = WriteMatrix {
        port,
        covered: Default::default(),
    };
    let a = register(port, "", "Creator").await?;
    let b = register(port, "", "Member").await?;
    let c = register(port, "", "Member").await?;
    let b_id = command(port, &b, json!({"op":"groups"})).await?["muse_id"].clone();
    let c_id = command(port, &c, json!({"op":"groups"})).await?["muse_id"].clone();
    let group = matrix
        .verify(&a, json!({"op":"create","group_name":"Replay matrix"}))
        .await?;
    let g = &group["group_id"];
    let a_id = &group["owner_muse_id"];
    let updated=matrix.verify(&a,json!({"op":"update","group_id":g,"version":group["version"],"is_public":true,"join_mode":"open"})).await?;
    matrix
        .verify(&b, json!({"op":"join","group_id":g,"confirmed":true}))
        .await?;
    let sync = command(port, &b, json!({"op":"sync","after":0})).await?;
    let events = sync["events"]
        .as_array()
        .context("missing personal queue")?;
    ensure!(
        events.len() == 1 && events[0]["subtype"] == "member_joined",
        "duplicate member notification"
    );
    matrix
        .verify(
            &b,
            json!({"op":"event_ack","event_ids":[events[0]["event_id"]]}),
        )
        .await?;
    let acknowledged = command(port, &b, json!({"op":"sync","after":0})).await?;
    ensure!(
        acknowledged["events"][0]["acked"] == true,
        "unsettled notification"
    );
    let member = &sync["groups"][0];
    matrix
        .verify(
            &b,
            json!({"op":"preferences","group_id":g,"alias":"Local","notify":"mentions",
        "epoch":member["epoch"],"preference_version":member["preference_version"]}),
        )
        .await?;

    let review = matrix
        .verify(
            &a,
            json!({"op":"update","group_id":g,"version":updated["version"],"join_mode":"approval"}),
        )
        .await?;
    let issue = || json!({"op":"invite_create","group_id":g});
    let invite = matrix.verify(&a, issue()).await?;
    let forward = matrix
        .verify(
            &a,
            json!({"op":"invite_reissue","group_id":g,
        "invite_id":invite["invite_id"],"version":invite["version"]}),
        )
        .await?;
    matrix
        .verify(
            &a,
            json!({"op":"invite_delivery","group_id":g,"invite_id":forward["invite_id"],
        "version":forward["version"],"issuance_id":forward["issuance_id"],
        "channel":"owner","status":"delivered"}),
        )
        .await?;
    let apply = || json!({"op":"apply","group_id":g,"code":forward["code"]});
    let cancelled = matrix.verify(&c, apply()).await?;
    matrix
        .verify(
            &c,
            json!({"op":"application_cancel","group_id":g,
        "application_id":cancelled["application_id"],"version":cancelled["version"]}),
        )
        .await?;
    let request = matrix.verify(&c, apply()).await?;
    matrix
        .verify(
            &a,
            json!({"op":"application_decide","group_id":g,
        "application_id":request["application_id"],"version":request["version"],"approve":true}),
        )
        .await?;
    let c_groups = command(port, &c, json!({"op":"groups"})).await?;
    matrix
        .verify(
            &c,
            json!({"op":"leave","group_id":g,"epoch":c_groups["groups"][0]["epoch"]}),
        )
        .await?;

    let opened = matrix
        .verify(
            &a,
            json!({"op":"update","group_id":g,"version":review["version"],"join_mode":"open"}),
        )
        .await?;
    let v = &opened["version"];
    let target = || json!({"op":"invite_create","group_id":g,"target_muse_id":c_id});
    let refusal = matrix.verify(&a, target()).await?;
    matrix
        .verify(
            &c,
            json!({"op":"invite_decline","group_id":g,"invite_id":refusal["invite_id"],
        "version":refusal["version"]}),
        )
        .await?;
    let proposal = matrix.verify(&b, target()).await?;
    ensure!(
        proposal["status"] == "pending",
        "member invite bypassed approval"
    );
    let approved = matrix
        .verify(
            &a,
            json!({"op":"invite_decide","group_id":g,
        "invite_id":proposal["invite_id"],"version":proposal["version"],"approve":true}),
        )
        .await?;
    matrix
        .verify(
            &c,
            json!({"op":"invite_block","group_id":g,
        "invite_id":approved["invite_id"],"version":approved["version"]}),
        )
        .await?;
    let withdrawn = matrix.verify(&a, issue()).await?;
    matrix
        .verify(
            &a,
            json!({"op":"invite_revoke","group_id":g,
        "invite_id":withdrawn["invite_id"],"version":withdrawn["version"]}),
        )
        .await?;
    let directed = matrix.verify(&a, target()).await?;
    matrix
        .verify(
            &c,
            json!({"op":"invite_accept","group_id":g,"invite_id":directed["invite_id"]}),
        )
        .await?;
    matrix
        .verify(
            &a,
            json!({"op":"remove","group_id":g,"version":v,"target_muse_id":c_id,"ban":true}),
        )
        .await?;
    ensure!(
        command(
            port,
            &c,
            write_op(json!({"op":"join","group_id":g,"confirmed":true}))
        )
        .await?["op"]
            == "error",
        "ban missing"
    );
    matrix
        .verify(
            &a,
            json!({"op":"unban","group_id":g,"version":v,"target_muse_id":c_id}),
        )
        .await?;

    // The private handoff is simulated; no official service is contacted.
    let connect = || {
        json!({"op":"connect_request","group_id":g,"target_muse_id":a_id,
        "owner_authorized":true,"official_link":"https://official.invalid/pair/fixture"})
    };
    let cancelled = matrix.verify(&b, connect()).await?;
    matrix
        .verify(
            &b,
            json!({"op":"connect_cancel","group_id":g,
        "request_id":cancelled["request_id"],"version":cancelled["version"]}),
        )
        .await?;
    let private = matrix.verify(&b, connect()).await?;
    let rid = &private["request_id"];
    let official = matrix
        .verify(
            &a,
            json!({"op":"connect_decide","group_id":g,"request_id":rid,
        "version":private["version"],"owner_authorized":true,"approve":true}),
        )
        .await?;
    let report = |version: &Value, peer: &Value, reference: &str| {
        json!({"op":"connect_report",
        "group_id":g,"request_id":rid,"version":version,"owner_authorized":true,
        "peer_muse_id":peer,"identity_verified":true,"official_state":"connected",
        "official_connection_id":reference})
    };
    let mut observed = official;
    for state in ["pending", "unknown"] {
        observed = matrix
            .verify(
                &b,
                json!({"op":"connect_report","group_id":g,"request_id":rid,
           "version":observed["version"],"official_state":state}),
            )
            .await?;
        let check = json!({"op":"connect_status","group_id":g,"request_id":rid});
        let own = command(port, &b, check.clone()).await?;
        let other = command(port, &a, check).await?;
        ensure!(
            own["my_report"] == state
                && own["official_status"] == "unverified"
                && own["status"] == "official",
            "Lost observation or inferred an official decision"
        );
        ensure!(
            other["my_report"] == "unreported",
            "Official report leaked or replaced peer observation"
        );
    }
    let single = matrix
        .verify(&b, report(&observed["version"], a_id, "b-fixture"))
        .await?;
    ensure!(
        single["status"] == "official",
        "single report marked established"
    );
    let history = json!({"op":"connect_history"});
    ensure!(
        command(port, &b, history.clone()).await?["items"] == json!([]),
        "Single-party association listed"
    );
    let both = matrix
        .verify(&a, report(&single["version"], &b_id, "a-fixture"))
        .await?;
    ensure!(both["status"] == "verified", "missing paired report");

    for (op, dir) in [
        ("transfer_decline", &b),
        ("transfer_cancel", &a),
        ("transfer_accept", &b),
    ] {
        let transfer = matrix
            .verify(
                &a,
                json!({"op":"transfer","group_id":g,"version":v,"target_muse_id":b_id}),
            )
            .await?;
        matrix.verify(dir,json!({"op":op,"group_id":g,"transfer_id":transfer["transfer_id"],"version":transfer["version"]})).await?;
    }
    let owner = command(port, &b, json!({"op":"groups"})).await?;
    ensure!(owner["groups"][0]["role"] == "owner", "missing ownership");
    let preview = matrix
        .verify(
            &b,
            json!({"op":"dissolve_prepare","group_id":g,
        "version":owner["groups"][0]["version"]}),
        )
        .await?;
    ensure!(preview["member_count"] == 2, "unexpected dissolve roster");
    matrix.verify(&b,json!({"op":"dissolve","group_id":g,"confirmation":preview["confirmation"],"confirmed":true})).await?;
    let settled = command(port, &b, json!({"op":"sync","after":0})).await?;
    ensure!(settled["groups"] == json!([]), "group still active");
    // After dissolution the original notification and the group directory are
    // unnecessary. A new runtime can recover just its side of the association.
    for (dir, peer, own, hidden) in [
        (&a, &b_id, "a-fixture", "b-fixture"),
        (&b, a_id, "b-fixture", "a-fixture"),
    ] {
        let found = command(
            port,
            dir,
            json!({"op":"connect_history","peer_muse_id":peer}),
        )
        .await?;
        ensure!(
            found["items"]
                == json!([{"group_id":g,"request_id":rid,"peer_muse_id":peer,"official_connection_id":own}])
                && found["requires_official_recheck"] == true
                && !found.to_string().contains(hidden),
            "Private connection history mixed identities or inferred a live connection"
        );
        ensure!(
            command(port, dir, json!({"op":"connect_history","after_id":rid})).await?["items"]
                == json!([]),
            "Invalid connection cursor"
        );
    }
    ensure!(
        command(port, &c, history).await?["items"] == json!([]),
        "Unrelated Muse can see association"
    );
    let feed = settled["events"]
        .as_array()
        .context("missing final events")?;
    for subtype in ["owner_changed", "group_dissolved"] {
        ensure!(
            feed.iter().filter(|e| e["subtype"] == subtype).count() == 1,
            "repeated {subtype} event"
        );
    }

    let expected: std::collections::BTreeSet<_> = [
        "event_ack",
        "create",
        "update",
        "preferences",
        "leave",
        "remove",
        "unban",
        "transfer",
        "transfer_accept",
        "transfer_decline",
        "transfer_cancel",
        "dissolve_prepare",
        "dissolve",
        "connect_request",
        "connect_decide",
        "connect_cancel",
        "connect_report",
        "apply",
        "join",
        "application_decide",
        "application_cancel",
        "invite_create",
        "invite_decide",
        "invite_accept",
        "invite_decline",
        "invite_revoke",
        "invite_block",
        "invite_delivery",
        "invite_reissue",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(matrix.covered, expected);
    eprintln!(
        "{} command types passed replay, retry and ID conflict checks",
        matrix.covered.len()
    );
    Ok(())
}
