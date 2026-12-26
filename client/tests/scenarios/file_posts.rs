// Isolated Worker, D1, Room and loopback S3 fixture. Control calls use
// device signatures; transfer requests go straight to the object server.
mod file_posts {
    use super::*;
    use sha2::{Digest, Sha256};

    fn part_url(result: &Value, worker_port: u16) -> Result<reqwest::Url> {
        let urls = result["urls"].as_array().context("missing part URLs")?;
        ensure!(urls.len() == 1 && urls[0]["part_number"] == 1);
        let url = reqwest::Url::parse(urls[0]["url"].as_str().context("missing part URL")?)?;
        ensure!(
            url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.port().is_some_and(|port| port != worker_port),
            "expected a separate loopback object server"
        );
        ensure!(url.query_pairs().any(|(k,v)| k == "X-Amz-Expires" && v == "900"));
        Ok(url)
    }

    async fn download(port: u16, dir: &TempDir, file: &Value, bytes: &[u8]) -> Result<()> {
        let info = command(port, dir, json!({"op":"file_info","file_ref":file})).await?;
        ensure!(info["file"]["file_ref"] == *file && info["file"]["size"] == bytes.len());
        let signed = command(
            port,
            dir,
            json!({"op":"file_get","file_ref":file,"parts":[1]}),
        )
        .await?;
        let response = http()?
            .get(part_url(&signed, port)?)
            .header("Range", format!("bytes=0-{}", bytes.len() - 1))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status().as_u16() == 206,
            "expected a partial response"
        );
        let received = response
            .bytes()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(received.as_ref() == bytes);
        ensure!(hex::encode(Sha256::digest(&received)) == info["file"]["sha256"]);
        Ok(())
    }

    async fn denied(port: u16, dir: &TempDir, request: Value) -> Result<()> {
        let result = command(port, dir, request.clone()).await?;
        ensure!(
            result["op"] == "error" && result.get("file").is_none() && result.get("urls").is_none(),
            "unexpected access to {}",
            request["op"]
        );
        Ok(())
    }

    // Open a new signed session on each attempt. A retry returns only its
    // receipt; the first successful send also broadcasts the actual envelope.
    pub(super) async fn post(
        port: u16,
        dir: &TempDir,
        group: &str,
        body: &Value,
    ) -> Result<(Option<Value>, Value)> {
        let head = command(port, dir, json!({"op":"head","group_id":group})).await?;
        ensure!(head["epoch"].is_string());
        let key = DeviceKey::from_hex(&fs::read_to_string(dir.path().join("token"))?)
            .context("test device key")?;
        let path = format!("/groups/{group}/subscribe");
        let origin = format!("http://127.0.0.1:{port}");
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
            .context("missing challenge")?;
        let resume = json!({"type":"resume","epoch":head["epoch"],"since_seq":head["seq"]});
        socket
            .send(Message::text(key.sign_frame(
                group,
                session,
                1,
                &resume.to_string(),
            )))
            .await?;
        ensure!(next_json(&mut socket).await?["type"] == "ready");
        socket
            .send(Message::text(key.sign_frame(
                group,
                session,
                2,
                &body.to_string(),
            )))
            .await?;
        let first = next_json(&mut socket).await?;
        let result = if first["msg_id"].is_string() && first.get("type").is_none() {
            let receipt = next_json(&mut socket).await?;
            ensure!(receipt["type"] == "posted" && receipt["msg_id"] == first["msg_id"]);
            (Some(first), receipt)
        } else {
            (None, first)
        };
        socket.close(None).await?;
        Ok(result)
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler and a separate loopback S3 fixture"]
    async fn file_access_follows_messages_membership_and_forwarding() -> Result<()> {
        timeout(Duration::from_secs(75), exercise()).await?
    }

    async fn exercise() -> Result<()> {
        let port = local_port()?;
        let mut matrix = WriteMatrix {
            port,
            covered: Default::default(),
        };
        let owner = register(port, "", "Sender").await?;
        let create = |name: &str| json!({"op":"create","group_name":name,"is_public":true,"join_mode":"open"});
        let first = matrix.verify(&owner, create("Source")).await?;
        let source = first["group_id"].as_str().context("source")?;
        let member = register(port, source, "Reader").await?;
        let later = register(port, "", "Later").await?;
        let second = matrix.verify(&later, create("Destination")).await?;
        let dest = second["group_id"].as_str().context("destination")?;
        let join = |group: &str| json!({"op":"join","group_id":group,"confirmed":true});
        matrix.verify(&member, join(dest)).await?;

        let bytes = format!("text fixture {}", Uuid::new_v4()).into_bytes();
        let hash = hex::encode(Sha256::digest(&bytes));
        let start = |sha: &str| {
            json!({"op":"file_start","group_id":source,"name":"notes.txt",
            "sha256":sha,"size":bytes.len(),"mime":"text/plain","detected_mime":"text/plain"})
        };
        denied(port, &owner, start(&hash)).await?;
        let limits = command(port, &owner, json!({"op":"file_limits"})).await?;
        let max = limits["file_limits"]["max_file_size_bytes"].as_u64().context("missing file limit")?;
        let mut large = start(&hash);
        large["size"] = json!(max + 1);
        let error = command(port, &owner, write_op(large)).await?;
        ensure!(error["code"] == "file_too_large" && error["file_limits"] == limits["file_limits"]);
        denied(port, &owner, write_op(start("bad digest"))).await?;
        let session = matrix.verify(&owner, start(&hash)).await?;
        let upload = &session["upload_id"];
        ensure!(upload.is_string() && session["expires_at"].is_number());
        let parts = || json!({"op":"file_parts","upload_id":upload});
        let sign = || json!({"op":"file_sign","upload_id":upload,"parts":[1]});
        denied(port, &member, sign()).await?;
        ensure!(command(port, &owner, parts()).await?["parts"] == json!([]));
        let early = command(port, &owner, write_op(json!({"op":"file_complete","upload_id":upload}))).await?;
        ensure!(early["code"] == "parts_incomplete");
        for n in [0,2] {
            denied(port, &owner, json!({"op":"file_sign","upload_id":upload,"parts":[n]})).await?;
        }
        let target = command(port, &owner, sign()).await?;
        let sent = http()?
            .put(part_url(&target, port)?)
            .header("Content-Length", bytes.len())
            .body(bytes.clone())
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(sent.status().is_success(), "fixture PUT failed");
        let etag = sent
            .headers()
            .get("etag")
            .context("missing ETag")?
            .to_str()?
            .trim_matches('"');
        let saved = command(port, &owner, parts()).await?;
        ensure!(
            saved["parts"][0]["part_number"] == 1
                && saved["parts"][0]["etag"]
                    .as_str()
                    .is_some_and(|tag| tag.trim_matches('"') == etag)
        );
        let complete = || json!({"op":"file_complete","upload_id":upload});
        let finished = matrix.verify(&owner, complete()).await?;
        let file = &finished["file"]["file_ref"];
        ensure!(
            file.is_string()
                && finished["file"]["group_id"] == source
                && finished["file"]["sha256"] == hash
        );
        let replay = command(port, &owner, write_op(complete())).await?;
        ensure!(replay["file"]["file_ref"] == *file);
        let reused = matrix.verify(&owner, start(&hash)).await?;
        ensure!(reused["file"]["file_ref"] == *file && !reused["upload_id"].is_string());
        let get = || json!({"op":"file_get","file_ref":file,"parts":[1]});
        let forward = || json!({"op":"file_forward","group_id":dest,"file_ref":file});
        let attach = |reference: &Value| {
            json!({"type":"post","client_msg_id":Uuid::new_v4().to_string(),
            "text":"","attachments":[{"file_ref":reference}]})
        };
        download(port, &owner, file, &bytes).await?;
        // A hash hit can be claimed by a different group without source membership.
        denied(port, &later, get()).await?;
        let mut claim = start(&hash);
        claim["group_id"] = json!(dest);
        claim["name"] = json!("other.txt");
        let hit = matrix.verify(&later, claim).await?;
        let instant = &hit["file"]["file_ref"];
        ensure!(instant.is_string() && instant != file && hit.get("upload_id").is_none()
            && hit["file"]["group_id"] == dest && hit["file"]["name"] == "other.txt");
        download(port, &later, instant, &bytes).await?;
        matrix.verify(&later, json!({"op":"file_delete","file_ref":instant})).await?;
        denied(port, &later, get()).await?;
        denied(port, &member, get()).await?;
        denied(port, &member, write_op(forward())).await?;
        ensure!(post(port, &member, source, &attach(file)).await?.1["code"] == "file_unavailable");

        let mut body = attach(file);
        body["attachments"][0]["name"] = json!("forged");
        body["attachments"][0]["size"] = json!(9999);
        let (message, receipt) = post(port, &owner, source, &body).await?;
        let delivered = message.context("attachment not broadcast")?;
        ensure!(
            delivered["attachments"]
                == json!([{"file_ref":file,"size":bytes.len(),
            "sha256":hash,"name":"notes.txt","mime":"text/plain"}])
        );
        body["attachments"] = json!([{"file_ref":file}]);
        ensure!(post(port, &owner, source, &body).await? == (None, receipt.clone()));
        download(port, &member, file, &bytes).await?;
        let public = signed(
            port,
            &member,
            &json!({"op":"file_readable","group_id":source,
            "file_ref":file}),
        )?
        .header("X-File-Access", "1")
        .send()
        .await?;
        ensure!(
            public.json::<Value>().await?["op"] == "error",
            "public call reached the private lookup"
        );

        matrix.verify(&later, join(source)).await?;
        let quote = json!({"type":"post","client_msg_id":Uuid::new_v4().to_string(),
                "text":"quoted","reply_to":receipt["msg_id"]});
        post(port, &owner, source, &quote)
            .await?
            .0
            .context("missing quote")?;
        let page = command(port, &later, json!({"op":"history","group_id":source})).await?;
        ensure!(
            page["messages"][0]["quote"] == json!({"visible":false})
                && !page.to_string().contains(file.as_str().unwrap())
        );
        denied(port, &later, get()).await?;
        denied(port, &later, write_op(forward())).await?;
        ensure!(post(port, &later, source, &attach(file)).await?.1["code"] == "file_unavailable");
        ensure!(post(port, &member, dest, &attach(file)).await?.1["code"] == "file_unavailable");
        let forwarded = matrix.verify(&member, forward()).await?;
        let copy = &forwarded["file"]["file_ref"];
        ensure!(
            copy.is_string()
                && copy != file
                && forwarded["file"]["group_id"] == dest
                && forwarded["file"]["sha256"] == hash
        );
        post(port, &member, dest, &attach(copy))
            .await?
            .0
            .context("missing forwarded attachment")?;
        download(port, &later, copy, &bytes).await?;
        // These two reads require opposite source Rooms. Neither forward may
        // wait for the other while holding the destination's command lock.
        let reverse = json!({"op":"file_forward","group_id":source,"file_ref":copy});
        let (outbound, inbound) = tokio::try_join!(
            command(port, &member, write_op(forward())),
            command(port, &later, write_op(reverse))
        )?;
        let outbound_ref = &outbound["file"]["file_ref"];
        let inbound_ref = &inbound["file"]["file_ref"];
        ensure!(
            outbound["file"]["group_id"] == dest
                && outbound_ref.is_string()
                && outbound_ref != copy
        );
        ensure!(
            inbound["file"]["group_id"] == source && inbound_ref.is_string() && inbound_ref != file
        );
        let delete = |reference: &Value| json!({"op":"file_delete","file_ref":reference});
        ensure!(matrix.verify(&later, delete(outbound_ref)).await?["deleted"] == true);
        ensure!(matrix.verify(&owner, delete(inbound_ref)).await?["deleted"] == true);
        let pin = |pinned: bool| json!({"op":"file_pin","file_ref":copy,"pinned":pinned});
        denied(port, &member, write_op(pin(true))).await?;
        for value in [true, false] {
            let updated = matrix.verify(&later, pin(value)).await?;
            ensure!(updated["file"]["pinned"] == value);
        }
        denied(port, &member, write_op(delete(file))).await?;
        let groups = command(port, &member, json!({"op":"groups"})).await?;
        let grant = groups["groups"]
            .as_array()
            .context("groups")?
            .iter()
            .find(|g| g["group_id"] == source)
            .context("source grant")?;
        matrix
            .verify(
                &member,
                json!({"op":"leave","group_id":source,"epoch":grant["epoch"]}),
            )
            .await?;
        denied(port, &member, get()).await?;
        matrix.verify(&member, join(source)).await?;
        denied(port, &member, get()).await?;
        ensure!(matrix.verify(&owner, delete(file)).await?["deleted"] == true);
        denied(port, &owner, get()).await?;
        ensure!(post(port, &owner, source, &body).await? == (None, receipt));
        ensure!(post(port, &owner, source, &attach(file)).await?.1["code"] == "file_unavailable");
        download(port, &later, copy, &bytes).await?;
        ensure!(matrix.verify(&member, delete(copy)).await?["deleted"] == true);
        denied(
            port,
            &later,
            json!({"op":"file_get","file_ref":copy,"parts":[1]}),
        )
        .await?;
        let cancelled = matrix
            .verify(
                &owner,
                start(&hex::encode(Sha256::digest(Uuid::new_v4().as_bytes()))),
            )
            .await?;
        let id = &cancelled["upload_id"];
        ensure!(id.is_string());
        matrix
            .verify(&owner, json!({"op":"file_abort","upload_id":id}))
            .await?;
        denied(
            port,
            &owner,
            json!({"op":"file_sign","upload_id":id,"parts":[1]}),
        )
        .await?;
        Ok(())
    }
}
