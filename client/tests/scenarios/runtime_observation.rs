// Included only in scripts/verify-runtime.sh's disposable checkout.
// The service's ISO timestamp and the reader's clock are on the same host.
// Read the committed row before claiming it. This is an upper bound that
// includes post acknowledgement and polling, never an estimate from send time.
async fn arrival(db: &rusqlite::Connection, group: &str, seq: i64) -> Result<(String, i64)> {
    use rusqlite::OptionalExtension;
    timeout(Duration::from_secs(20), async {
        loop {
            let row: Option<(String, i64)> = db.query_row(
                "SELECT msg_id,CAST(round((julianday(json_extract(envelope,'$.ts'))-2440587.5)*86400000) AS INTEGER)
                FROM inbox WHERE group_id=?1 AND seq=?2",
                (group,seq), |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
            if let Some((id,ms)) = row {
                let elapsed=SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64 - ms;
                ensure!(elapsed >= 0, "clock moved backwards");
                return Ok((id,elapsed));
            }
            sleep(Duration::from_millis(2)).await;
        }
    }).await?
}

#[tokio::test]
#[ignore = "only via the local verification runner"]
async fn measure_group_delivery_and_restart() -> Result<()> {
    let port = local_port()?;
    let evidence = PathBuf::from(env::var("MUSE_TEST_RUN")?);
    let a = register(port, "", "Writer").await?;
    let b = register(port, "", "Reader").await?;
    let alice = Daemon::start(a.path())?;
    let bob = Daemon::start(b.path())?;
    let g = alice
        .request(write_op(json!({"op":"create","group_name":"Local test"})))
        .await?;
    let group = &g["group_id"];
    alice.request(write_op(json!({"op":"update","group_id":group,"version":g["version"],"is_public":true,"join_mode":"open"}))).await?;
    bob.request(write_op(
        json!({"op":"join","group_id":group,"confirmed":true}),
    ))
    .await?;
    sleep(Duration::from_millis(800)).await;
    let dir = PathBuf::from(env::var("MUSE_SAMPLE_DIR")?);
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("samples.jsonl"))?;
    let db = rusqlite::Connection::open_with_flags(
        b.path().join("inbox.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut last = 0;
    for n in 1..=41 {
        let mut reconnect = None;
        if n == 21 {
            fs::write(evidence.join("restart"), "ready")?;
            timeout(Duration::from_secs(75), async {
                while !evidence.join("worker_ready").is_file() {
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await?;
            reconnect = Some(std::time::Instant::now());
        }
        let text = format!("{n} 群消息测试");
        let post = json!({"op":"post","data":{"group_id":group,"client_msg_id":Uuid::new_v4().to_string(),"text":text}});
        let start = std::time::Instant::now();
        let reply = alice.request(post.clone()).await?;
        let queued = reply["op"] == "queued";
        ensure!(
            reply["client_msg_id"] == post["data"]["client_msg_id"]
                && ((queued && reply["group_id"] == *group)
                    || (reply["op"] == "posted" && reply["seq"] == last + 1)),
            "post failed or sequence gap at {n}"
        );
        last += 1;
        // After restart the directory may still be refreshing. Observe actual
        // delivery at the reader before any retry can help an offline writer.
        let (id, arrival) = arrival(&db, group.as_str().context("group ID")?, last).await?;
        ensure!(queued || reply["msg_id"] == id, "post receipt mismatch");
        let pulled = bob
            .request(json!({"op":"pull","group_id":group,"limit":1}))
            .await?;
        let elapsed = start.elapsed().as_micros();
        let msg = &pulled["data"];
        ensure!(
            msg["msg_id"] == id
                && msg["seq"] == last
                && msg["text"] == text
                && msg["sender"]["muse_name"] == "Writer"
                && msg["group_id"] == *group
                && msg["group_name"] == "Local test",
            "group envelope mismatch"
        );
        let replay = queued || n % 5 == 0 || n == 21;
        if replay {
            let again = alice.request(post).await?;
            ensure!(
                again["op"] == "posted" && again["msg_id"] == msg["msg_id"] && again["seq"] == last,
                "lost idempotency"
            );
        }
        let ack = bob
            .request(json!({"op":"ack","msg_ids":[msg["msg_id"]]}))
            .await?;
        ensure!(ack["count"] == 1, "ack failed");
        ensure!(
            bob.request(json!({"op":"unread_count","group_id":group}))
                .await?["count"]
                == 0,
            "duplicate row"
        );
        let sample = json!({"n":n, "send_to_pull_us":elapsed, "server_to_queue_ms":arrival,
            "retried":replay, "queued":queued, "after_restart":reconnect.is_some()});
        writeln!(output, "{sample}")?;
    }
    Ok(())
}
