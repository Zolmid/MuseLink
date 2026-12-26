mod join_questions {
    use super::*;

    async fn rejected(port: u16, actor: &TempDir, body: Value, code: &str) -> Result<Value> {
        let reply = command(port, actor, write_op(body)).await?;
        assert_eq!(reply["op"], "error");
        assert_eq!(reply["code"], code);
        Ok(reply)
    }

    fn answered(mut request: Value, question: &Value, answer: Value) -> Value {
        request["join_answer"] = json!({"question_id":question["id"],"answer":answer});
        request
    }

    // A review is delivered once and remains recoverable from the current owner's queue.
    async fn review(
        port: u16,
        actor: &TempDir,
        application: &Value,
        expected: Option<&Value>,
    ) -> Result<()> {
        let inbox = command(port, actor, json!({"op":"sync"})).await?;
        let pending = command(port, actor, json!({"op":"pending"})).await?;
        for list in [&inbox["events"], &pending["items"]] {
            let mut matches = list.as_array().context("review queue")?.iter().filter(|i| {
                i["application_id"] == application["application_id"]
                    && (i["subtype"] == "join_request" || i["kind"] == "application")
            });
            let item = matches.next();
            assert_eq!(item.map(|i| &i["join_response"]), expected);
            assert!(matches.next().is_none());
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn public_multiselect_grading_and_question_revisions() -> Result<()> {
        let port = local_port()?;
        let owner = register(port, "", "Host").await?;
        let guest = register(port, "", "Reader").await?;
        let mut matrix = WriteMatrix {
            port,
            covered: Default::default(),
        };
        let setup = |mode: &str, question: &Value| {
            json!({
                "op":"create","group_name":"The library","is_public":true,
                "join_mode":mode,"join_question":question
            })
        };
        let mut question = json!({"type":"multiple","review":"auto","prompt":"Pick two",
            "options":["A","B","C","D","E"],"correct":[1,3]});
        rejected(port, &owner, setup("open", &question), "invalid_question").await?;
        for invalid in [
            json!({"type":"text","prompt":"Why?","review":"auto"}),
            json!({"type":"single","prompt":"Pick one","options":["A"]}),
            json!({"type":"multiple","prompt":"Pick","options":["A"," B ","B"]}),
            json!({"type":"multiple","prompt":"Pick","options":["A","B","C","D","E","F"]}),
            json!({"type":"single","prompt":"Pick","options":["A","B"],"review":"auto","correct":[1,2]}),
        ] {
            rejected(
                port,
                &owner,
                setup("approval", &invalid),
                "invalid_question",
            )
            .await?;
        }
        let group = matrix.verify(&owner, setup("approval", &question)).await?;
        let gid = &group["group_id"];
        let number = group_number(&group)?;
        let public = &group["join_question"];
        assert!(public["id"].is_string() && public.get("correct").is_none());
        question["id"] = public["id"].clone();
        let discovery =
            command(port, &guest, json!({"op":"discover","group_number":number})).await?;
        assert_eq!(discovery["groups"][0]["join_question"], *public);
        let apply = json!({"op":"apply","group_number":number});
        let missing = rejected(port, &guest, apply.clone(), "answer_required").await?;
        assert_eq!(missing["join_question"], *public);
        for invalid in [
            json!([]),
            json!([3, 1, 3]),
            json!([0, 3]),
            json!([1, 6]),
            json!(1),
            json!(["1", 3]),
        ] {
            let error = rejected(
                port,
                &guest,
                answered(apply.clone(), public, invalid),
                "invalid_answer",
            )
            .await?;
            assert_eq!(error["join_question"], *public);
        }
        for wrong in [json!([1]), json!([1, 3, 4]), json!([2, 3])] {
            let error = rejected(
                port,
                &guest,
                answered(apply.clone(), public, wrong),
                "incorrect_answer",
            )
            .await?;
            assert_eq!(error["join_question"], *public);
        }
        let accepted = matrix
            .verify(&guest, answered(apply.clone(), public, json!([3, 1])))
            .await?;
        assert_eq!(accepted["status"], "joined");
        assert!(accepted.get("application_id").is_none());
        for op in ["groups", "sync"] {
            for (who, expected) in [(&owner, &question), (&guest, public)] {
                let snapshot = command(port, who, json!({"op":op})).await?;
                assert_eq!(snapshot["groups"][0]["join_question"], *expected);
                assert_eq!(snapshot["groups"][0]["member_count"], 2);
                if op == "sync" {
                    let compact = command(port, who, json!({"op":"sync","compact":true})).await?;
                    let route = &compact["groups"][0];
                    let keys = [
                        "group_id",
                        "group_name",
                        "epoch",
                        "live_after",
                        "alias",
                        "notify",
                        "small_group",
                    ];
                    assert_eq!(compact["groups"].as_array().unwrap().len(), 1);
                    assert_eq!(route.as_object().unwrap().len(), keys.len());
                    for key in keys {
                        assert_eq!(route.get(key), snapshot["groups"][0].get(key));
                    }
                    for key in ["muse_id", "events", "pending_action_ids", "more"] {
                        assert_eq!(compact[key], snapshot[key]);
                    }
                }
            }
        }

        let update = |prev: &Value| json!({"op":"update","group_id":gid,"version":prev["version"]});
        let mut change = update(&group);
        change["join_question"] = Value::Null;
        rejected(port, &guest, change, "forbidden").await?;
        let mut rename = update(&group);
        rename["group_name"] = json!("Reading room");
        let renamed = admission_write(port, &owner, rename).await?;
        assert_eq!(renamed["join_question"], *public);
        let mut repeat = update(&renamed);
        question["correct"] = json!([3, 1]);
        repeat["join_question"] = question.clone();
        let same = admission_write(port, &owner, repeat).await?;
        assert_eq!(same["join_question"], *public);

        // Changing only the key must retire the old revision, even when the prompt is identical.
        let mut edit = update(&same);
        question["correct"] = json!([2, 3]);
        edit["join_question"] = question.clone();
        let revised = matrix.verify(&owner, edit).await?;
        let current = &revised["join_question"];
        assert!(current["id"].is_string() && current.get("correct").is_none());
        assert_ne!(current["id"], public["id"]);
        let other = register(port, "", "Visitor").await?;
        let stale = answered(apply.clone(), public, json!([2, 3]));
        let error = rejected(port, &other, stale, "question_changed").await?;
        assert_eq!(error["join_question"], *current);
        let mut clear = update(&revised);
        clear["join_question"] = Value::Null;
        let cleared = admission_write(port, &owner, clear).await?;
        assert!(cleared["join_question"].is_null());
        let stale = answered(apply.clone(), current, json!([2, 3]));
        let error = rejected(port, &other, stale, "question_changed").await?;
        assert!(error["join_question"].is_null());
        let plain = admission_write(port, &other, apply).await?;
        assert_eq!(plain["status"], "pending");
        let mut restore = update(&cleared);
        restore["join_question"] = question;
        let restored = admission_write(port, &owner, restore).await?;
        assert_ne!(restored["join_question"]["id"], public["id"]);
        review(port, &owner, &plain, None).await?;
        let mut open = update(&restored);
        open["join_mode"] = json!("open");
        let opened = admission_write(port, &owner, open).await?;
        assert!(opened["join_question"].is_null());
        let stale = answered(
            json!({"op":"apply","group_number":number}),
            &restored["join_question"],
            json!([2, 3]),
        );
        let error = rejected(port, &other, stale, "question_changed").await?;
        assert_eq!(error.get("join_question"), Some(&Value::Null));
        let discover =
            command(port, &other, json!({"op":"discover","group_number":number})).await?;
        assert!(discover["groups"][0]["join_question"].is_null());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler D1 and Room"]
    async fn private_invites_manual_answers_and_review_handoff() -> Result<()> {
        let port = local_port()?;
        let owner = register(port, "", "Host").await?;
        let member = register(port, "", "Successor").await?;
        let guest = register(port, "", "Applicant").await?;
        let mut matrix = WriteMatrix {
            port,
            covered: Default::default(),
        };
        let group = admission_write(
            port,
            &owner,
            json!({
                "op":"create","group_name":"Studio","is_public":false,"join_mode":"approval",
                "join_question":{"type":"single","review":"auto","prompt":"Which one?",
                    "options":["A","B"],"correct":[2]}
            }),
        )
        .await?;
        let gid = &group["group_id"];
        let invite =
            admission_write(port, &owner, json!({"op":"invite_create","group_id":gid})).await?;
        assert_eq!(invite["approval_required"], false);
        let preview = json!({"op":"invite_preview","code":invite["code"]});
        let view = command(port, &member, preview.clone()).await?;
        assert_eq!(view["join_mode"], "approval");
        assert_eq!(view["approval_required"], false);
        let single = &view["join_question"];
        assert!(single["id"].is_string() && single.get("correct").is_none());
        assert_eq!(invite["join_question"], *single);
        let applicant = command(port, &guest, json!({"op":"groups"})).await?;
        let directed = admission_write(
            port,
            &owner,
            json!({"op":"invite_create","group_id":gid,
                "target_muse_id":applicant["muse_id"]}),
        )
        .await?;
        let target = &directed["invite_id"];
        let notices = command(port, &guest, json!({"op":"sync"})).await?;
        let pending = command(port, &guest, json!({"op":"pending"})).await?;
        for queue in [&notices["events"], &pending["items"]] {
            let item = queue
                .as_array()
                .context("invite queue")?
                .iter()
                .find(|item| item["invite_id"] == *target)
                .context("directed invitation")?;
            assert_eq!(item["join_question"], *single);
            assert_eq!(item["approval_required"], false);
        }
        let accept = json!({"op":"invite_accept","group_id":gid,"code":invite["code"]});
        let private = answered(json!({"op":"apply","group_id":gid}), single, json!([2]));
        rejected(port, &member, private, "forbidden").await?;
        rejected(
            port,
            &member,
            answered(accept.clone(), single, json!([1, 2])),
            "invalid_answer",
        )
        .await?;
        rejected(
            port,
            &member,
            answered(accept.clone(), single, json!([1])),
            "incorrect_answer",
        )
        .await?;
        let joined = matrix
            .verify(&member, answered(accept, single, json!([2])))
            .await?;
        assert_eq!(joined["status"], "joined");
        assert_eq!(command(port, &guest, preview).await?["code"], "invite_used");

        // An unconsumed invitation follows the new question and review mode.
        let manual = admission_write(
            port,
            &owner,
            json!({"op":"update","group_id":gid,"version":group["version"],
                "join_question":{"type":"text","prompt":"What do you draw?"}}),
        )
        .await?;
        let view = command(
            port,
            &guest,
            json!({"op":"invite_preview","invite_id":target}),
        )
        .await?;
        assert_eq!(view["approval_required"], true);
        let text = &view["join_question"];
        assert_eq!(text["review"], "manual");
        assert_eq!(*text, manual["join_question"]);
        let fresh = command(port, &guest, json!({"op":"sync"})).await?;
        let notice = fresh["events"]
            .as_array()
            .context("events")?
            .iter()
            .find(|item| item["invite_id"] == *target)
            .context("refreshed invite")?;
        assert_eq!(notice["join_question"], *text);
        assert_eq!(notice["approval_required"], true);
        let accept = json!({"op":"invite_accept","group_id":gid,"invite_id":target});
        rejected(port, &guest, accept.clone(), "answer_required").await?;
        for invalid in [json!("  "), json!("图".repeat(501)), json!([1])] {
            rejected(
                port,
                &guest,
                answered(accept.clone(), text, invalid),
                "invalid_answer",
            )
            .await?;
        }
        let response = json!({"question":text,"answer":"城市"});
        let request = answered(accept.clone(), text, json!("  城市  "));
        let application = matrix.verify(&guest, request.clone()).await?;
        assert_eq!(application["status"], "pending");
        let again = admission_write(port, &guest, request.clone()).await?;
        assert_eq!(again["application_id"], application["application_id"]);
        assert_eq!(again["expires_at"], application["expires_at"]);
        let mut changed = request.clone();
        changed["reason"] = json!("Different reason");
        rejected(port, &guest, changed, "already_pending").await?;
        rejected(
            port,
            &guest,
            answered(accept, text, json!("Other")),
            "already_pending",
        )
        .await?;
        review(port, &owner, &application, Some(&response)).await?;
        review(port, &member, &application, None).await?;

        let multiple = admission_write(
            port,
            &owner,
            json!({"op":"update","group_id":gid,"version":manual["version"],"is_public":true,
                "join_question":{"type":"multiple","prompt":"Materials","options":["Ink","Chalk","Oil"]}}),
        )
        .await?;
        review(port, &owner, &application, None).await?;
        let notices = command(port, &guest, json!({"op":"sync"})).await?;
        assert_eq!(
            notices["events"]
                .as_array()
                .context("events")?
                .iter()
                .filter(|item| item["subtype"] == "application_result"
                    && item["application_id"] == application["application_id"]
                    && item["status"] == "invalid")
                .count(),
            1
        );
        let error = rejected(port, &guest, request, "question_changed").await?;
        let choices = &multiple["join_question"];
        assert_eq!(error["join_question"], *choices);
        let decide = |app: &Value, version: u64| {
            json!({"op":"application_decide","group_id":gid,
            "version":version,"application_id":app["application_id"],"approve":true})
        };
        rejected(port, &owner, decide(&application, 1), "conflict").await?;
        let application = admission_write(
            port,
            &guest,
            answered(json!({"op":"apply","group_id":gid}), choices, json!([3, 1])),
        )
        .await?;
        let response = json!({"question":choices,"answer":[1,3]});
        review(port, &owner, &application, Some(&response)).await?;
        let successor = command(port, &member, json!({"op":"groups"})).await?;
        let transfer = admission_write(
            port,
            &owner,
            json!({"op":"transfer","group_id":gid,
            "version":multiple["version"],"target_muse_id":successor["muse_id"],
            "target_epoch":successor["groups"][0]["epoch"]}),
        )
        .await?;
        admission_write(
            port,
            &member,
            json!({"op":"transfer_accept","group_id":gid,
            "transfer_id":transfer["transfer_id"],"version":transfer["version"]}),
        )
        .await?;
        review(port, &owner, &application, None).await?;
        review(port, &member, &application, Some(&response)).await?;
        rejected(port, &owner, decide(&application, 2), "forbidden").await?;
        rejected(port, &member, decide(&application, 1), "conflict").await?;
        let admitted = matrix.verify(&member, decide(&application, 2)).await?;
        assert_eq!(admitted["status"], "joined");
        review(port, &member, &application, None).await?;
        let memberships = command(port, &guest, json!({"op":"groups"})).await?;
        assert_eq!(memberships["groups"][0]["group_id"], *gid);
        Ok(())
    }
}
