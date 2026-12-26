// Exercise two distinct daemon homes and the MCP stdio binary against
// disposable Wrangler. Only the object-storage endpoint is a stand-in.
mod file_daemon {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::{Seek, SeekFrom};

    async fn call(d: &Daemon, name: &str, args: Value) -> Result<Value> {
        mcp_tool(Path::new(env!("CARGO_BIN_EXE_muselink")), &d.1, name, args)
            .await
            .with_context(|| format!("MCP {name}"))
    }

    fn digest(path: &Path) -> Result<String> {
        let mut hash = Sha256::new();
        std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
        Ok(hex::encode(hash.finalize()))
    }

    // Optional limit-size exercise. Stop an actual daemon after the first
    // durable checkpoint and reopen the same queue in a new process.
    async fn restart(d: Daemon, home: &Path, queued: &Value) -> Result<Daemon> {
        let query = json!({"op":"file_status","task_id":queued["task_id"]});
        let partial = loop {
            let state = d.request(query.clone()).await?;
            ensure!(!matches!(state["status"].as_str(),Some("failed" | "cancelled" | "done")), "missing intermediate checkpoint");
            if state["confirmed_parts"].as_u64().is_some_and(|n|n>0) {
                ensure!(state["confirmed_parts"] != state["total_parts"]);
                break state;
            }
            sleep(Duration::from_millis(10)).await;
        };
        drop(d);
        let d = Daemon::start(home)?;
        let state = d.request(query).await?;
        ensure!(state["upload_id"] == partial["upload_id"] && state["task_id"] == partial["task_id"]);
        ensure!(state["confirmed_bytes"].as_u64() >= partial["confirmed_bytes"].as_u64());
        eprintln!("{} daemon restarted after {} of {} parts",partial["direction"],partial["confirmed_parts"],partial["total_parts"]);
        Ok(d)
    }

    async fn done(d: &Daemon, initial: &Value, size: u64, parts: u64) -> Result<Value> {
        let id = initial["task_id"].as_str().context("missing transfer ID")?;
        loop {
            let task = call(d, "group_file_status", json!({"task_id":id})).await?;
            ensure!(task["task_id"] == id && task["waiting"] == initial["waiting"]);
            let bytes = task["confirmed_bytes"].as_u64().context("bytes")?;
            let percent = task["progress_percent"].as_u64().context("progress")?;
            ensure!(bytes <= size && percent <= 100);
            match task["status"].as_str() {
                Some("done") => {
                    ensure!(bytes == size && percent == 100 && task["size"] == size);
                    ensure!(task["total_parts"] == parts && task["confirmed_parts"] == parts);
                    return Ok(task);
                }
                Some("queued" | "hashing" | "uploading" | "downloading" | "verifying") => {
                    sleep(Duration::from_millis(100)).await;
                }
                _ => anyhow::bail!(
                    "{} transfer stopped at {} with {}",
                    task["direction"],
                    task["status"],
                    task["error"]
                ),
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable local Wrangler and a separate loopback S3 fixture"]
    async fn multipart_mcp_transfers_wake_only_when_requested() -> Result<()> {
        let at_limit = std::env::var("MUSELINK_TEST_FILE_LIMIT").as_deref() == Ok("1");
        timeout(Duration::from_secs(if at_limit {300} else {100}), exercise(at_limit)).await?
    }

    async fn exercise(at_limit: bool) -> Result<()> {
        let port = local_port()?;
        let a = register(port, "", "File sender").await?;
        let created = command(
            port,
            &a,
            write_op(
                json!({"op":"create","group_name":"Transfers","is_public":true,"join_mode":"open"}),
            ),
        )
        .await?;
        let group = created["group_id"].as_str().context("group creation")?;
        let b = register(port, group, "File recipient").await?;
        let sender = Daemon::start(a.path())?;
        let reader = Daemon::start(b.path())?;
        // Joining broadcasts one personal event to each member, including
        // the new arrival. Consume those receipts before counting file wakes.
        let joined = reader.request(json!({"op":"groups"})).await?;
        let owner = sender.request(json!({"op":"groups"})).await?;
        for (daemon, account) in [(&sender, &owner), (&reader, &joined)] {
            ensure!(daemon.request(json!({"op":"unread_count"})).await?["count"] == 1);
            let batch = call(daemon, "group_pull", json!({"personal_only":true})).await?;
            let notice = &batch["messages"][0];
            ensure!(batch["count"] == 1 && batch["receipt"].is_string());
            ensure!(
                notice["scope"] == "personal"
                    && notice["subtype"] == "member_joined"
                    && notice["group_id"] == group
                    && notice["muse_id"] == joined["muse_id"]
                    && notice["recipient_epoch"] == account["groups"][0]["epoch"]
            );
            ensure!(mcp_ack(&daemon.1, &notice["msg_id"], &batch["receipt"]).await?["count"] == 1);
            ensure!(daemon.request(json!({"op":"unread_count"})).await?["count"] == 0);
        }
        let limits = &call(&sender, "group_limits", json!({})).await?["file_limits"];
        let chunk = limits["chunk_size_bytes"].as_u64().context("chunk size")?;
        let max = limits["max_file_size_bytes"].as_u64().context("max size")?;
        let size = if at_limit {max} else {chunk.checked_add(16).context("file size")?};
        ensure!(chunk >= 64 && size > chunk && size <= max);
        let parts = size.div_ceil(chunk);

        // Distinct bytes on each side of the part boundary catch incorrect
        // offsets and prevent a prior run from satisfying the upload by hash.
        let dir = a.path().join("sender-only");
        fs::create_dir(&dir)?;
        let source = dir.join("shared.bin");
        {
            let mut file = fs::File::create(&source)?;
            file.write_all(b"\x89PNG\r\n\x1a\n")?;
            for index in 1..parts {
                file.seek(SeekFrom::Start(chunk * index - 16))?;
                file.write_all(Uuid::new_v4().as_bytes())?;
                file.write_all(Uuid::new_v4().as_bytes())?;
            }
            file.set_len(size)?;
        }
        let sha = digest(&source)?;
        let upload =
            json!({"group_id":group,"path":source,"operation_id":Uuid::new_v4().to_string()});
        let first = call(&sender, "group_upload_file", upload.clone()).await?;
        ensure!(first["waiting"] == false && first["direction"] == "upload");
        let sender = if at_limit {restart(sender, a.path(), &first).await?} else {sender};
        let sent = done(&sender, &first, size, parts).await?;
        ensure!(sent["detected_mime"] == "image/png" && sent["file"]["mime"] == "image/png");
        let reference = sent["file_ref"].as_str().context("file reference")?;
        ensure!(
            sent["sha256"] == sha && sent["group_id"] == group && sent["upload_id"].is_string()
        );
        ensure!(!sent.to_string().contains("sender-only"));
        let retry = call(&sender, "group_upload_file", upload.clone()).await?;
        ensure!(retry["task_id"] == first["task_id"] && retry["file_ref"] == reference);
        // A direct retry omits MCP's default waiting flag. Both entry points
        // must recover the same completed task, including after a restart.
        let mut direct = upload;
        direct["op"] = json!("file_upload");
        ensure!(sender.request(direct.clone()).await? == retry);
        direct["waiting"] = json!(true);
        ensure!(sender.raw(direct).await?["code"] == "operation_conflict");
        ensure!(call(&sender, "group_pull", json!({"wake_only":true})).await?["count"] == 0);
        ensure!(call(&sender, "group_unread_count", json!({})).await?["count"] == 0);

        let post = json!({"group_id":group,"client_msg_id":Uuid::new_v4().to_string(),
            "attachments":[{"file_ref":reference}]});
        let receipt = call(&sender, "group_post", post.clone()).await?;
        ensure!(receipt["op"] == "posted" && receipt["msg_id"].is_string());
        ensure!(call(&sender, "group_post", post).await? == receipt);
        while reader.request(json!({"op":"unread_count"})).await?["count"] == 0 {
            sleep(Duration::from_millis(50)).await;
        }
        let batch = call(&reader, "group_pull", json!({"group_id":group})).await?;
        let msg = &batch["messages"][0];
        ensure!(
            batch["count"] == 1
                && batch["receipt"].is_string()
                && msg["msg_id"] == receipt["msg_id"]
        );
        ensure!(
            msg["attachments"]
                == json!([{"file_ref":reference,"name":"shared.bin",
            "sha256":sha,"size":size,"mime":"image/png"}])
        );
        ensure!(!msg.to_string().contains("sender-only"));
        let dest = b
            .path()
            .join(".local/share/muselink/files")
            .join(reference)
            .join("shared.bin");
        ensure!(
            !dest.try_exists()?
                && call(&reader, "group_file_status", json!({})).await?["tasks"] == json!([])
        );
        ensure!(mcp_ack(&reader.1, &msg["msg_id"], &batch["receipt"]).await?["count"] == 1);

        let download =
            json!({"file_ref":reference,"waiting":true,"operation_id":Uuid::new_v4().to_string()});
        let queued = call(&reader, "group_download_file", download.clone()).await?;
        ensure!(queued["direction"] == "download" && queued["waiting"] == true);
        let reader = if at_limit {restart(reader, b.path(), &queued).await?} else {reader};
        let received = done(&reader, &queued, size, parts).await?;
        ensure!(received["detected_mime"] == "image/png");
        ensure!(received["path"] == json!(dest) && received["file_ref"] == reference);
        ensure!(received["sha256"] == sha && digest(&dest)? == sha && digest(&source)? == sha);
        // Use the same CLI request as the hook. The receipt from the attachment
        // message cannot acknowledge the local completion event.
        let wake = reader
            .cli_pull(json!({"op":"pull","wake_only":true,"with_receipt":true,"limit":50}))
            .await?;
        let event = &wake["messages"][0];
        ensure!(event["kind"] == "system" && event["scope"] == "local" && event["notify"] == true);
        ensure!(
            event["subtype"] == "download_done"
                && event["task_id"] == queued["task_id"]
                && event["file_ref"] == reference
                && event["path"] == received["path"]
        );
        let id = &event["msg_id"];
        ensure!(mcp_ack(&reader.1, id, &batch["receipt"]).await?["count"] == 0);
        ensure!(mcp_ack(&reader.1, id, &wake["receipt"]).await?["count"] == 1);
        ensure!(mcp_ack(&reader.1, id, &wake["receipt"]).await?["count"] == 0);
        let replay = call(&reader, "group_download_file", download.clone()).await?;
        ensure!(replay["task_id"] == queued["task_id"] && replay["path"] == received["path"]);
        let mut direct = download;
        direct["op"] = json!("file_download");
        ensure!(reader.request(direct.clone()).await? == replay);
        direct["waiting"] = json!(false);
        ensure!(reader.raw(direct).await?["code"] == "operation_conflict");
        ensure!(call(&reader, "group_unread_count", json!({})).await?["count"] == 0);
        for daemon in [&sender, &reader] {
            let list = call(daemon, "group_file_status", json!({})).await?;
            ensure!(list["tasks"].as_array().context("transfer queue")?.len() == 1);
        }
        Ok(())
    }
}
