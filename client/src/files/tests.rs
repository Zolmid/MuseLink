//! Isolated signed metadata peer and object store. All data is synthetic and
//! lives in a temporary directory or the loopback process.
use super::*;
use crate::inbox::Filter;
use anyhow::{Context, ensure};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Mutex,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
const REF: &str = "f_456789abcdef0123456789abcdef0123";
const CHUNK: usize = 8;
const DATA: &[u8] = b"\x89PNG\r\n\x1a\n0123456789ABCDEFGHIJKL";
const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Default)]
struct Object {
    bytes: Vec<u8>,
    parts: BTreeMap<u32, Vec<u8>>,
    puts: Vec<u32>,
    gets: Vec<u32>,
    starts: Vec<String>,
    completes: Vec<String>,
    aborts: usize,
    nonces: HashSet<String>,
    instant: bool,
    forbidden: bool,
    corrupt: bool,
    expired: bool,
    stale_url: bool,
    uploaded: bool,
    throttled: bool,
    stalled: bool,
    wrong_range: bool,
    fail_put: bool,
}

impl Object {
    fn file(&self) -> Value {
        json!({"file_ref":REF,"name":"../../out.png","size":self.bytes.len(),"group_id":"g",
            "mime":"text/plain","sha256":hex::encode(Sha256::digest(&self.bytes))})
    }

    fn command(&mut self, v: &Value, base: &str) -> Value {
        let op = v["op"].as_str().unwrap();
        match op {
            "file_limits" => {
                json!({"op":op,"file_limits":{"max_file_size_bytes":80,"chunk_size_bytes":CHUNK,
                "max_parts":10,"max_upload_concurrency":3,"max_download_concurrency":3,
                "max_retries":1,"retry_base_ms":1,"retry_cap_ms":1}})
            }
            _ if self.forbidden => json!({"op":"error","code":"forbidden"}),
            "file_start" => {
                assert!(v.get("path").is_none());
                assert_eq!(v["sha256"], self.file()["sha256"]);
                if !self.bytes.is_empty() {
                    assert_eq!(v["detected_mime"], "image/png")
                }
                self.starts.push(v["operation_id"].as_str().unwrap().into());
                if self.instant {
                    return json!({"op":op,"file":self.file()});
                }
                json!({"op":op,"upload_id":"up_test","chunk_size_bytes":CHUNK,"expires_at":now()+500})
            }
            "file_parts" if self.expired => {
                self.expired = false;
                json!({"op":"error","code":"upload_expired"})
            }
            "file_parts" if self.uploaded => json!({"op":op,"status":"uploaded"}),
            "file_parts" => {
                json!({"op":op,"parts": self.parts.keys().map(|n|json!({"part_number":n,"etag":"test"})).collect::<Vec<_>>(),
                "chunk_size_bytes":CHUNK,"expires_at":now()+500})
            }
            "file_sign" | "file_get" => {
                let urls=v["parts"].as_array().unwrap().iter().map(|n|
                    json!({"part_number":n,"url":format!("{base}/object/{n}?signature=test")})).collect::<Vec<_>>();
                let expires = if self.stale_url {
                    self.stale_url = false;
                    now() - 1
                } else {
                    now() + 120
                };
                json!({"op":op,"urls":urls,"expires_at":expires})
            }
            "file_complete" => {
                if !self.uploaded {
                    assert_eq!(
                        self.parts.values().flatten().copied().collect::<Vec<_>>(),
                        self.bytes
                    )
                }
                self.completes
                    .push(v["operation_id"].as_str().unwrap().into());
                json!({"op":op,"file":self.file()})
            }
            "file_info" => json!({"op":op,"file":self.file(),"chunk_size_bytes":CHUNK}),
            "file_abort" => {
                self.aborts += 1;
                json!({"op":op})
            }
            _ => panic!("unexpected command {op}"),
        }
    }
}

struct Fixture {
    home: tempfile::TempDir,
    endpoint: String,
    state: Arc<Mutex<Object>>,
    listener: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl Fixture {
    async fn new() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = listener.local_addr()?.to_string();
        let base = format!("http://{endpoint}");
        let state = Arc::new(Mutex::new(Object {
            bytes: DATA.to_vec(),
            ..Object::default()
        }));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (base, shared) = (base.clone(), shared.clone());
                tokio::spawn(async move {
                    let _ = peer(stream, &base, &shared).await;
                });
            }
        });
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("sample.txt"), DATA)?;
        Ok(Self {
            home,
            endpoint,
            state,
            listener: task,
        })
    }
    async fn queue(&self) -> Result<Files> {
        let db = Inbox::open(&self.home.path().join("db"))?;
        let remote =
            Arc::new(Remote::new(&format!("ws://{}", self.endpoint), KEY, db.clone()).await?);
        let mut queue = Files::open(db, remote).await?;
        queue.download_root = Some(self.home.path().join("files"));
        Ok(queue)
    }
    fn upload(&self) -> Value {
        json!({"op":"file_upload","path":self.home.path().join("sample.txt"),"mime":"text/plain","group_id":"g","operation_id":"upload1"})
    }
}

async fn peer(stream: TcpStream, base: &str, state: &Mutex<Object>) -> Result<()> {
    let mut io = BufReader::new(stream);
    let mut head = String::new();
    io.read_line(&mut head).await?;
    let mut words = head.split_whitespace();
    let method = words.next().context("method")?;
    let path = words.next().context("path")?;
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        ensure!(io.read_line(&mut line).await? > 0);
        if line.trim().is_empty() {
            break;
        }
        let (key, value) = line.trim().split_once(": ").context("header")?;
        headers.insert(key.to_ascii_lowercase(), value.to_owned());
    }
    let len = headers
        .get("content-length")
        .map(|v| v.parse::<usize>())
        .transpose()?
        .unwrap_or(0);
    let mut bytes = vec![0; len];
    io.read_exact(&mut bytes).await?;
    let mut code = 200;
    let mut extra = String::new();
    let mut stall = false;
    let data = {
        let mut store = state.lock().unwrap();
        if method == "POST" {
            assert_eq!(path, "/v1/command");
            let auth = headers["authorization"].strip_prefix("MuseLink ").unwrap();
            let proof = muselink_auth::verify_post(auth, base, path, now() as i64, &bytes).unwrap();
            assert!(store.nonces.insert(proof.nonce));
            let result = store.command(&serde_json::from_slice(&bytes)?, base);
            serde_json::to_vec(&result)?
        } else {
            assert!(!headers.contains_key("authorization"));
            let n = path
                .strip_prefix("/object/")
                .and_then(|s| s.strip_suffix("?signature=test"))
                .unwrap()
                .parse::<u32>()?;
            let offset = (n as usize - 1) * CHUNK;
            let end = (offset + CHUNK).min(store.bytes.len());
            stall = store.stalled && n > 1;
            if method == "PUT" {
                assert_eq!(headers["content-length"], (end - offset).to_string());
                assert_eq!(bytes, store.bytes[offset..end]);
                store.puts.push(n);
                if store.fail_put {
                    code = 503;
                } else if store.throttled {
                    code = 429;
                    extra = "Retry-After: 0\r\n".into();
                    store.throttled = false;
                } else {
                    store.parts.insert(n, bytes);
                    extra = "ETag: \"test\"\r\n".into();
                }
                vec![]
            } else {
                assert_eq!(method, "GET");
                store.gets.push(n);
                let range = format!("{offset}-{}", end - 1);
                assert_eq!(headers["range"], format!("bytes={range}"));
                code = 206;
                if !store.wrong_range {
                    extra = format!("Content-Range: bytes {range}/{}\r\n", store.bytes.len());
                }
                let mut data = store.bytes[offset..end].to_vec();
                if store.corrupt {
                    data[0] ^= 1
                }
                data
            }
        }
    };
    if stall {
        sleep(Duration::from_secs(10)).await;
    }
    io.get_mut()
        .write_all(
            format!(
                "HTTP/1.1 {code} Test\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n",
                data.len()
            )
            .as_bytes(),
        )
        .await?;
    io.get_mut().write_all(&data).await?;
    Ok(())
}

async fn until(
    q: &Files,
    direction: Direction,
    id: &str,
    done: impl Fn(&Value) -> bool,
) -> Result<Value> {
    let poll = async {
        loop {
            let v = q.status("file_status", Some(id.to_owned())).await?;
            if done(&v) {
                return Ok(v);
            }
            if v["status"] == "failed"
                || (v["status"] == "paused" && v["retry_at"].as_u64().unwrap_or(0) > now())
            {
                anyhow::bail!("unexpected queue outcome {v}")
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        result=timeout(Duration::from_secs(6),poll)=>result?,
        _=q.worker(direction)=>anyhow::bail!("worker stopped"),
    }
}

#[tokio::test]
async fn durable_upload_retries_only_missing_parts_and_wakes_on_request() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    let mut req = f.upload();
    let first = q.dispatch(&req).await.unwrap();
    let id = first["task_id"].as_str().context("upload id")?;
    assert_eq!(first["queue_position"], 1);
    assert_eq!(first["status"], "queued");
    assert_eq!(first["detected_mime"], "image/png");
    assert_eq!(q.dispatch(&req).await.unwrap()["task_id"], id);
    req["waiting"] = json!(false);
    req["locale"] = json!("en");
    assert_eq!(q.dispatch(&req).await.unwrap()["task_id"], id);
    req["waiting"] = json!(true);
    assert_eq!(
        q.dispatch(&req).await.unwrap()["code"],
        "operation_conflict"
    );
    req["operation_id"] = json!("upload2");
    let other = f.home.path().join("other.png");
    std::fs::write(&other, DATA)?;
    req["path"] = json!(other);
    let duplicate = q.dispatch(&req).await.unwrap();
    assert_eq!(duplicate["task_id"], id);
    assert_eq!(duplicate["waiting"], true);
    {
        let mut store = f.state.lock().unwrap();
        store.parts.insert(1, DATA[..CHUNK].to_vec());
        store.stale_url = true;
        store.throttled = true;
    }
    drop(q);
    let q = f.queue().await?;
    let done = until(&q, Direction::Upload, id, |v| v["status"] == "done").await?;
    assert_eq!(done["confirmed_bytes"], DATA.len());
    assert_eq!(done["retries"], 1);
    assert_eq!(done["progress_percent"], 100);
    assert_eq!(done["file_ref"], REF);
    assert!(!done.to_string().contains("signature=test"));
    {
        let store = f.state.lock().unwrap();
        assert_eq!(store.starts.len(), 1);
        assert_eq!(store.completes.len(), 1);
        assert_eq!(store.puts.len(), DATA.len().div_ceil(CHUNK));
        assert!(!store.puts.contains(&1));
    }
    let msgs =
        q.db.claim(
            None,
            50,
            Some("a".into()),
            Filter {
                wake_only: true,
                personal_only: false,
            },
        )
        .await?
        .messages;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["subtype"], "upload_done");
    assert_eq!(msgs[0]["file_ref"], REF);
    let mid = msgs[0]["msg_id"].as_str().unwrap().to_owned();
    assert_eq!(q.db.ack(vec![mid.clone()], Some("stale".into())).await?, 0);
    assert_eq!(q.db.ack(vec![mid], Some("a".into())).await?, 1);
    assert!(q.db.next_ack().await?.is_none());
    Ok(())
}

fn download() -> Value {
    json!({"op":"file_download","operation_id":"download","file_ref":REF})
}

#[tokio::test]
async fn download_publication_rolls_back_on_io_error_and_honors_prior_cancel() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    let mut request = download();
    request["waiting"] = json!(true);
    let first = q.dispatch(&request).await.unwrap();
    let id = first["task_id"].as_str().context("task id")?;
    let mut task = q
        .next(Direction::Download)
        .await?
        .0
        .context("queued download")?;
    task.name = "out.png".into();
    task.path = f.home.path().join(&task.name);
    task.status = "done".into();
    let staged = f.home.path().join(format!(".{id}.part"));
    let publish = || q.persist(&task, Some(staged.clone()));
    assert_eq!(publish().await.unwrap_err().code, "local_io");
    assert_eq!(q.dispatch(&request).await.unwrap()["status"], "queued");
    assert_eq!(q.db.count(None).await?, 0);

    std::fs::write(&staged, DATA)?;
    let cancel = json!({"op":"file_cancel","operation_id":"cancel","task_id":id});
    assert_eq!(q.dispatch(&cancel).await.unwrap()["status"], "cancelling");
    assert_eq!(publish().await.unwrap_err().code, "cancelled");
    until(&q, Direction::Download, id, |v| v["status"] == "cancelled").await?;
    assert!(!task.path.exists() && !staged.exists());
    assert_eq!(q.db.count(None).await?, 0);
    Ok(())
}

#[tokio::test]
async fn sparse_range_recovery_verifies_hash_without_background_wake() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    f.state.lock().unwrap().stalled = true;
    let first = q.dispatch(&download()).await.unwrap();
    let id = first["task_id"].as_str().context("task id")?;
    let partial = until(&q, Direction::Download, id, |v| v["confirmed_parts"] == 1).await?;
    assert!(partial.get("path").is_none());
    assert_eq!(partial["confirmed_bytes"], CHUNK);
    drop(q);
    {
        let mut store = f.state.lock().unwrap();
        store.stalled = false;
        store.gets.clear();
    }
    let q = f.queue().await?;
    let done = until(&q, Direction::Download, id, |v| v["status"] == "done").await?;
    let path = f.home.path().join("files").join(REF).join("out.png");
    assert_eq!(done["path"], json!(path));
    assert_eq!(std::fs::read(path)?, DATA);
    assert!(!f.state.lock().unwrap().gets.contains(&1));
    assert_eq!(q.db.count(None).await?, 0);
    Ok(())
}

#[tokio::test]
async fn accepted_session_survives_shutdown_and_cancel_aborts_once() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    f.state.lock().unwrap().stalled = true;
    let first = q.dispatch(&f.upload()).await.unwrap();
    let id = first["task_id"].as_str().unwrap();
    let partial = until(&q, Direction::Upload, id, |v| v["confirmed_parts"] == 1).await?;
    assert_eq!(partial["confirmed_bytes"], CHUNK);
    drop(q);
    {
        let mut s = f.state.lock().unwrap();
        s.stalled = false;
        s.parts.retain(|&n, _| n == 1);
        s.puts.clear();
    }
    let q = f.queue().await?;
    let done = until(&q, Direction::Upload, id, |v| v["status"] == "done").await?;
    assert_eq!(done["upload_id"], "up_test");
    assert_eq!(q.db.count(None).await?, 0);
    {
        let mut store = f.state.lock().unwrap();
        assert_eq!(store.starts.len(), 1);
        assert!(!store.puts.contains(&1));
        store.parts.clear();
        store.stalled = true;
    }
    let mut again = f.upload();
    again["operation_id"] = json!("second");
    let queued = q.dispatch(&again).await.unwrap();
    let id = queued["task_id"].as_str().unwrap();
    let cancel = json!({"op":"file_cancel","operation_id":"cancel","task_id":id});
    until(&q, Direction::Upload, id, |v| v["confirmed_parts"] == 1).await?;
    assert_eq!(q.dispatch(&cancel).await.unwrap()["status"], "cancelling");
    drop(q);
    let q = f.queue().await?;
    until(&q, Direction::Upload, id, |v| v["status"] == "cancelled").await?;
    assert_eq!(q.dispatch(&cancel).await.unwrap()["status"], "cancelled");
    assert_eq!(f.state.lock().unwrap().aborts, 1);
    assert!(q.next(Direction::Upload).await?.0.is_none());
    Ok(())
}

#[tokio::test]
async fn retrying_an_abort_failure_never_resumes_upload() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    f.state.lock().unwrap().stalled = true;
    let first = q.dispatch(&f.upload()).await.unwrap();
    let id = first["task_id"].as_str().unwrap();
    until(&q, Direction::Upload, id, |v| v["confirmed_parts"] == 1).await?;
    f.state.lock().unwrap().forbidden = true;
    let cancel = json!({"op":"file_cancel","operation_id":"cancel","task_id":id});
    q.dispatch(&cancel).await;
    let failed = until(&q, Direction::Upload, id, |v| v["status"] == "failed").await?;
    assert_eq!(failed["error"], "forbidden");
    assert_eq!(failed["cancel_pending"], true);
    assert!(q.next(Direction::Upload).await?.0.is_none());
    drop(q);
    let q = f.queue().await?;
    f.state.lock().unwrap().forbidden = false;
    let resume = json!({"op":"file_resume","operation_id":"resume","task_id":id});
    assert_eq!(q.dispatch(&resume).await.unwrap()["status"], "cancelling");
    until(&q, Direction::Upload, id, |v| v["status"] == "cancelled").await?;
    let store = f.state.lock().unwrap();
    assert_eq!(store.aborts, 1);
    assert_eq!(store.starts.len(), 1);
    assert!(store.completes.is_empty());
    Ok(())
}

#[tokio::test]
async fn cached_download_rechecks_access_before_returning_a_path() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    let mut request = download();
    for i in 0..3 {
        request["operation_id"] = json!(format!("download:{i}"));
        let task = q.dispatch(&request).await.unwrap();
        let id = task["task_id"].as_str().unwrap();
        let result = until(&q, Direction::Download, id, |v| {
            v["status"] == if i < 2 { "done" } else { "failed" }
        })
        .await?;
        if i < 2 {
            assert_eq!(result["detected_mime"], "image/png");
            assert_eq!(std::fs::read(result["path"].as_str().unwrap())?, DATA);
        } else {
            assert_eq!(result["error"], "forbidden");
            assert!(result.get("path").is_none());
        }
        let mut store = f.state.lock().unwrap();
        assert_eq!(
            store.gets.len(),
            if i == 0 {
                DATA.len().div_ceil(CHUNK)
            } else {
                0
            }
        );
        store.gets.clear();
        store.forbidden = i == 1;
    }
    Ok(())
}

#[tokio::test]
async fn hash_hit_rechecks_membership_and_never_reuses_a_stale_done_ref() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    f.state.lock().unwrap().instant = true;
    for attempt in 0..2 {
        let mut request = f.upload();
        request["operation_id"] = json!(format!("upload{attempt}"));
        let initial = q.dispatch(&request).await.unwrap();
        let id = initial["task_id"].as_str().unwrap();
        let result = until(&q, Direction::Upload, id, |v| {
            v["status"] == if attempt == 0 { "done" } else { "failed" }
        })
        .await?;
        if attempt == 0 {
            assert_eq!(result["file_ref"], REF);
            assert!(f.state.lock().unwrap().puts.is_empty());
            f.state.lock().unwrap().forbidden = true;
        } else {
            assert_eq!(result["error"], "forbidden");
            assert!(result.get("file_ref").is_none() && result.get("file").is_none());
        }
    }
    let initial = q.dispatch(&download()).await.unwrap();
    let result = until(
        &q,
        Direction::Download,
        initial["task_id"].as_str().unwrap(),
        |v| v["status"] == "failed",
    )
    .await?;
    assert_eq!(result["error"], "forbidden");
    assert!(f.state.lock().unwrap().gets.is_empty());
    Ok(())
}

#[tokio::test]
async fn skip_reupload_after_lost_commit_and_restart_expired_session() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    {
        let mut store = f.state.lock().unwrap();
        store.expired = true;
        store.uploaded = true;
    }
    let first = q.dispatch(&f.upload()).await.unwrap();
    let done = until(
        &q,
        Direction::Upload,
        first["task_id"].as_str().unwrap(),
        |v| v["status"] == "done",
    )
    .await?;
    assert_eq!(done["session_restarts"], 1);
    let store = f.state.lock().unwrap();
    assert_eq!(store.starts.len(), 2);
    assert_ne!(store.starts[0], store.starts[1]);
    assert_eq!(store.completes.len(), 1);
    assert!(store.puts.is_empty());
    Ok(())
}

#[tokio::test]
async fn empty_upload_uses_one_zero_length_part_and_download_has_no_range() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    std::fs::write(f.home.path().join("sample.txt"), [])?;
    f.state.lock().unwrap().bytes.clear();
    let first = q.dispatch(&f.upload()).await.unwrap();
    let done = until(
        &q,
        Direction::Upload,
        first["task_id"].as_str().unwrap(),
        |v| v["status"] == "done",
    )
    .await?;
    assert_eq!(done["size"], 0);
    assert_eq!(f.state.lock().unwrap().puts, vec![1]);
    let second = q.dispatch(&download()).await.unwrap();
    let complete = until(
        &q,
        Direction::Download,
        second["task_id"].as_str().unwrap(),
        |v| v["status"] == "done",
    )
    .await?;
    assert_eq!(complete["total_parts"], 0);
    assert_eq!(
        std::fs::metadata(complete["path"].as_str().unwrap())?.len(),
        0
    );
    assert!(f.state.lock().unwrap().gets.is_empty());
    Ok(())
}

#[tokio::test]
async fn download_rejects_wrong_ranges_and_discards_corrupt_bytes() -> Result<()> {
    for bad_range in [false, true] {
        let f = Fixture::new().await?;
        let q = f.queue().await?;
        {
            let mut store = f.state.lock().unwrap();
            store.corrupt = !bad_range;
            store.wrong_range = bad_range;
        }
        let first = q.dispatch(&download()).await.unwrap();
        let failed = until(
            &q,
            Direction::Download,
            first["task_id"].as_str().unwrap(),
            |v| v["status"] == "failed",
        )
        .await?;
        assert_eq!(
            failed["error"],
            if bad_range {
                "invalid_range"
            } else {
                "hash_mismatch"
            }
        );
        assert!(failed.get("path").is_none());
        let dir = f.home.path().join("files").join(REF);
        assert!(!dir.join("out.png").exists());
        if !bad_range {
            assert_eq!(std::fs::read_dir(dir)?.count(), 0);
        }
        assert_eq!(q.db.count(None).await?, 0);
    }
    Ok(())
}

#[tokio::test]
async fn exhausted_parts_pause_then_fail_and_can_be_resumed() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    f.state.lock().unwrap().fail_put = true;
    let first = q.dispatch(&f.upload()).await.unwrap();
    let id = first["task_id"].as_str().unwrap();
    let paused = until(&q, Direction::Upload, id, |v| v["status"] == "paused").await?;
    assert!(paused["retry_at"].as_u64().unwrap() > now());
    assert_eq!(paused["concurrency"], 1);
    q.db.with(|db| {
        db.execute(
            "UPDATE file_tasks SET data=json_set(data,'$.retry_at',0) WHERE state='paused'",
            [],
        )?;
        Ok(())
    })
    .await?;
    let failed = until(&q, Direction::Upload, id, |v| v["status"] == "failed").await?;
    assert!(failed["failed_part"].is_number());
    assert_eq!(failed["error"], "storage_unavailable");
    assert_eq!(failed["upload_id"], "up_test");
    f.state.lock().unwrap().fail_put = false;
    let req = json!({"op":"file_resume","task_id":id,"operation_id":"again"});
    assert_eq!(q.dispatch(&req).await.unwrap()["status"], "queued");
    until(&q, Direction::Upload, id, |v| v["status"] == "done").await?;
    assert_eq!(q.dispatch(&req).await.unwrap()["status"], "done");
    assert_eq!(f.state.lock().unwrap().starts.len(), 1);
    Ok(())
}

#[tokio::test]
async fn advertised_cap_rejects_before_transfer_priority_precedes_fifo() -> Result<()> {
    let f = Fixture::new().await?;
    let q = f.queue().await?;
    let source = f.home.path().join("sample.txt");
    std::fs::write(&source, [0; 81])?;
    let over = q.dispatch(&f.upload()).await.unwrap();
    assert_eq!(over["code"], "file_too_large");
    assert_eq!(over["file_limits"]["max_file_size_bytes"], 80);
    assert!(f.state.lock().unwrap().starts.is_empty());
    let mut request = f.upload();
    let mut ids = vec![];
    for n in 0..3 {
        std::fs::write(&source, vec![n; 10 + n as usize])?;
        request["operation_id"] = json!(format!("id{n}"));
        request["waiting"] = json!(n == 2);
        let item = q.dispatch(&request).await.unwrap();
        ids.push(item["task_id"].clone());
    }
    let status = q
        .dispatch(&json!({"op":"file_status","task_id":null}))
        .await
        .unwrap();
    assert_eq!(status["tasks"].as_array().unwrap().len(), 3);
    for (i, n) in [2, 0, 1].into_iter().enumerate() {
        assert_eq!(status["tasks"][i]["task_id"], ids[n]);
        assert_eq!(status["tasks"][i]["queue_position"], i + 1);
    }
    Ok(())
}
