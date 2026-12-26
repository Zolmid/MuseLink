//! A subscription owns one receiver cursor and one durable FIFO. Both network
//! paths use the same membership epoch, sequence and immutable message IDs.
use super::*;
use std::sync::Weak;
use tokio::sync::Semaphore;

const STARTUP_GRACE: Duration = Duration::from_millis(1500);
pub(super) const POST_ACK: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(30);

// Fair admission across groups during a socket outage. Leave independent
// capacity for sending, directory refreshes and ACKs even with a large roster.
pub(super) struct Budget {
    next_pull: Mutex<Instant>,
    pulls: Semaphore,
    posts: Semaphore,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            next_pull: Mutex::new(Instant::now()),
            pulls: Semaphore::new(4),
            posts: Semaphore::new(4),
        }
    }

    async fn pace_pull(&self) {
        let mut next = self.next_pull.lock().await;
        sleep_until(*next).await;
        *next = Instant::now() + Duration::from_millis(150);
    }
}

type Receipts = HashMap<String, watch::Sender<Option<Value>>>;

#[derive(Default)]
pub(super) struct Mailbox {
    // Register and retire waiters under the same lock as queue insertion and
    // deletion. A caller retrying during completion cannot miss its receipt.
    waiters: Mutex<Receipts>,
    pub(super) wake: Notify,
}

struct Chat {
    group: String,
    epoch: String,
    server: Server,
    http: Client,
    db: Inbox,
    directory: Weak<RwLock<Directory>>,
    refresh: Arc<Notify>,
    budget: Arc<Budget>,
    mailbox: Arc<Mailbox>,
    first_pull: Instant,
}

pub(super) fn subscribe(remote: &Remote, group: String, epoch: String) -> Subscription {
    let mailbox = Arc::new(Mailbox::default());
    let chat = Chat {
        group,
        epoch: epoch.clone(),
        server: remote.server.clone(),
        http: remote.http.clone(),
        db: remote.db.clone(),
        directory: Arc::downgrade(&remote.routes),
        refresh: remote.refresh.clone(),
        budget: remote.chat_budget.clone(),
        mailbox: mailbox.clone(),
        first_pull: Instant::now() + STARTUP_GRACE,
    };
    let task = tokio::spawn(async move {
        let (tx, route) = watch::channel(None);
        // Cancelling a subscription stops all three paths, including a pending
        // retry. Only directory reconciliation can retire the old epoch.
        tokio::select! {
            _ = chat.server.clone().supervise(
                chat.group.clone(),chat.epoch.clone(),chat.db.clone(),tx,chat.refresh.clone()
            ) => {},
            _ = chat.receive(route.clone()) => {},
            _ = chat.drain(route) => {},
        }
    });
    Subscription {
        epoch,
        mailbox,
        task,
    }
}

impl Remote {
    pub(super) async fn queue_and_wait(&self, group: &str, frame: &Value) -> Result<Value> {
        let id = frame["client_msg_id"].as_str().context("missing post ID")?;
        let queued = || json!({"op":"queued","group_id":group,"client_msg_id":id});
        let (epoch, mailbox, mut receipt) = {
            // No network while holding this lock. The first verified sync after
            // an outage launches a drain even if no socket caller is waiting.
            let routes = self.routes.read().await;
            let Some(active) = &routes.active else {
                let Some(epoch) = self.db.membership_epoch(group).await? else {
                    return Ok(error("offline", Msg::Offline.text()));
                };
                return Ok(self
                    .db
                    .queue_post(group, &epoch, frame)
                    .await?
                    .unwrap_or_else(queued));
            };
            let Some(subscription) = active.get(group) else {
                return Ok(error("offline", Msg::Offline.text()));
            };
            let mailbox = &subscription.mailbox;
            let mut waiters = mailbox.waiters.lock().await;
            if let Some(rejection) = self
                .db
                .queue_post(group, &subscription.epoch, frame)
                .await?
            {
                return Ok(rejection);
            }
            // Also retire callers cancelled while awaiting socket I/O.
            waiters.retain(|_, waiter| !waiter.is_closed());
            let rx = waiters
                .entry(id.to_owned())
                .or_insert_with(|| watch::channel(None).0)
                .subscribe();
            mailbox.wake.notify_one();
            (subscription.epoch.clone(), Arc::downgrade(mailbox), rx)
        };
        if let Ok(Ok(reply)) = timeout(IO_TIMEOUT, receipt.wait_for(Option::is_some)).await {
            return Ok(reply.as_ref().expect("receipt is present").clone());
        }
        drop(receipt);
        if let Some(mailbox) = mailbox.upgrade() {
            let mut waiters = mailbox.waiters.lock().await;
            if waiters.get(id).is_some_and(watch::Sender::is_closed) {
                waiters.remove(id);
            }
        }
        if self.db.membership_epoch(group).await?.as_deref() != Some(&epoch) {
            return Ok(error(
                "stale_membership",
                crate::language::tr("Group membership changed", "群成员身份已变更"),
            ));
        }
        Ok(queued())
    }
}

impl Chat {
    async fn request(&self, data: Value) -> Result<Value> {
        let body = serde_json::to_vec(&data)?;
        ensure!(body.len() <= MAX_FRAME + 4096, "chat request too large");
        let url = self.server.http_base.join("/v1/chat")?;
        let response = self.server.signed_post(&self.http, url, body).await?;
        if matches!(response.status().as_u16(), 401 | 403) {
            if let Some(routes) = self.directory.upgrade() {
                Remote::invalidate(&routes, &self.refresh).await;
            }
            bail!("chat authentication rejected");
        }
        // A previous Worker may respond with 404 during rollback. Keep the
        // queue intact and let the ordinary WSS reconnect finish the work.
        let reply = Server::decode(response, DEFAULT_REPLY_LIMIT).await?;
        if reply["op"] == "error" {
            match reply["code"].as_str() {
                Some("revoked") => {
                    if let Some(routes) = self.directory.upgrade() {
                        Remote::invalidate(&routes, &self.refresh).await;
                    }
                    bail!("device revoked");
                }
                Some("forbidden" | "stale_membership" | "not_member") => self.refresh.notify_one(),
                _ => {}
            }
        }
        Ok(reply)
    }

    async fn receive(&self, mut route: watch::Receiver<Route>) {
        // During startup give the signed socket resume a short head start. A
        // background HTTP page must never delay a new WSS handshake.
        sleep_until(self.first_pull).await;
        loop {
            if route.wait_for(Option::is_none).await.is_err() {
                return;
            }
            tokio::select! {
                biased;
                ready = route.wait_for(Option::is_some) => if ready.is_err() {return},
                _ = self.poll_pages() => {},
            }
        }
    }

    async fn poll_pages(&self) {
        let mut backoff = FALLBACK;
        loop {
            match self.pull_page().await {
                Ok(more) => {
                    backoff = FALLBACK;
                    if !more {
                        sleep(FALLBACK).await;
                    }
                }
                Err(_) => {
                    sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_RETRY);
                }
            }
        }
    }

    async fn pull_page(&self) -> Result<bool> {
        let _slot = self.budget.pulls.acquire().await?;
        self.budget.pace_pull().await;
        let since = self.db.cursor(&self.group).await?;
        let reply = self
            .request(json!({"op":"chat_pull","group_id":self.group,
            "epoch":self.epoch,"since_seq":since}))
            .await?;
        let (messages, more) = validate_page(reply, &self.group, &self.epoch, since)?;
        self.db
            .enqueue_page(&self.group, &self.epoch, messages)
            .await?;
        Ok(more)
    }

    async fn drain(&self, mut route: watch::Receiver<Route>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let frame = match self.db.next_post(&self.group, &self.epoch).await {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    self.mailbox.wake.notified().await;
                    continue;
                }
                Err(_) => {
                    sleep(FALLBACK).await;
                    continue;
                }
            };
            let answer = self.attempt(&mut route, &frame).await;
            if let Ok(reply) = &answer
                && definitive(reply, &frame)
            {
                let mut waiters = self.mailbox.waiters.lock().await;
                if self
                    .db
                    .finish_post(&self.group, &self.epoch, &frame)
                    .await
                    .is_ok()
                {
                    if let Some(waiter) =
                        waiters.remove(frame["client_msg_id"].as_str().expect("queued ID"))
                    {
                        waiter.send_replace(Some(reply.clone()));
                    }
                    backoff = Duration::from_secs(1);
                    continue;
                }
            }
            // An ambiguous result retains this exact row at the head. A later
            // post in another group has its own worker and can still progress.
            let delay = answer
                .ok()
                .and_then(|r| r["retry_after"].as_u64())
                .map(|seconds| Duration::from_secs(seconds.clamp(1, 300)))
                .unwrap_or(backoff);
            // An in-flight HTTP write always gets its chance to finish.
            // If a new WSS session became ready meanwhile, skip the backoff.
            let reconnected = async {
                while route.changed().await.is_ok() {
                    if route.borrow_and_update().is_some() {
                        return;
                    }
                }
            };
            tokio::select! {
                _ = sleep(delay) => {},
                _ = reconnected => {},
            }
            backoff = (backoff * 2).min(MAX_RETRY);
        }
    }

    async fn attempt(&self, route: &mut watch::Receiver<Route>, frame: &Value) -> Result<Value> {
        if Instant::now() < self.first_pull {
            let _ = tokio::time::timeout_at(self.first_pull, route.wait_for(Option::is_some)).await;
        }
        let sender = route.borrow_and_update().clone();
        if let Some(sender) = sender {
            let (reply, rx) = oneshot::channel();
            if sender
                .try_send(Post {
                    data: frame.clone(),
                    reply,
                })
                .is_ok()
                && let Ok(Ok(answer)) = timeout(POST_ACK, rx).await
            {
                return Ok(answer);
            }
        }
        let _slot = self.budget.posts.acquire().await?;
        if route.has_changed()? && route.borrow().is_some() {
            bail!("new socket ready before HTTP submission");
        }
        self.request(json!({"op":"chat_post","group_id":self.group,
            "epoch":self.epoch,"frame":frame}))
            .await
    }
}

fn definitive(reply: &Value, frame: &Value) -> bool {
    let matches = reply["client_msg_id"] == frame["client_msg_id"];
    match reply["op"].as_str() {
        Some("posted") => {
            matches
                && reply["seq"].as_i64().is_some_and(|v| v > 0)
                && reply["msg_id"].as_str().is_some_and(|v| !v.is_empty())
        }
        // Unknown replies (including a newer protocol's failure codes)
        // are not evidence that the immutable write has been rejected.
        Some("error") => {
            (matches || reply.get("client_msg_id").is_none())
                && matches!(
                    reply["code"].as_str(),
                    Some(
                        "forbidden"
                            | "not_member"
                            | "stale_membership"
                            | "invalid_group"
                            | "invalid_frame"
                            | "invalid_post"
                            | "message_too_large"
                            | "id_conflict"
                            | "invalid_mentions"
                            | "invalid_reply"
                            | "file_unavailable"
                            | "mention_rate_limited"
                    )
                )
        }
        _ => false,
    }
}

fn validate_page(
    mut reply: Value,
    group: &str,
    epoch: &str,
    since: i64,
) -> Result<(Vec<Value>, bool)> {
    ensure!(
        reply["op"] == "chat_pull" && reply["group_id"] == group && reply["epoch"] == epoch,
        "chat page scope"
    );
    let Value::Array(rows) = reply["messages"].take() else {
        bail!("missing chat messages");
    };
    let more = reply["has_more"]
        .as_bool()
        .context("missing chat continuation")?;
    ensure!(
        rows.len() <= 128 && (!more || !rows.is_empty()),
        "invalid chat page"
    );
    let mut seq = since;
    for row in &rows {
        seq = seq.checked_add(1).context("chat sequence overflow")?;
        ensure!(
            row["group_id"] == group
                && row["epoch"] == epoch
                && row["delivery"] == "realtime"
                && row["seq"] == seq
                && row["msg_id"].as_str().is_some_and(|id| !id.is_empty()),
            "invalid chat row"
        );
    }
    ensure!(reply["next_seq"] == seq, "invalid chat cursor");
    Ok((rows, more))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use tokio_tungstenite::accept_async;

    fn row(seq: i64) -> Value {
        json!({"group_id":"g","epoch":"e","delivery":"realtime","seq":seq,
            "msg_id":format!("m{seq}"),"text":"hello"})
    }

    fn page() -> Value {
        json!({"op":"chat_pull","group_id":"g","epoch":"e",
            "messages":[row(1)],"next_seq":1,"has_more":false})
    }

    #[test]
    fn pull_checks_every_row_before_advancing() {
        assert_eq!(
            validate_page(page(), "g", "e", 0).unwrap(),
            (vec![row(1)], false)
        );
        for (pointer, value) in [
            ("/group_id", json!("h")),
            ("/epoch", json!("old")),
            ("/messages/0/epoch", json!("old")),
            ("/messages/0/group_id", json!("h")),
            ("/messages/0/delivery", json!("history")),
            ("/messages/0/seq", json!(2)),
            ("/messages/0/msg_id", json!("")),
            ("/next_seq", json!(2)),
            ("/has_more", json!(1)),
        ] {
            let mut broken = page();
            *broken.pointer_mut(pointer).unwrap() = value;
            assert!(validate_page(broken, "g", "e", 0).is_err(), "{pointer}");
        }
        let mut empty = page();
        empty["messages"] = json!([]);
        empty["next_seq"] = json!(0);
        empty["has_more"] = json!(true);
        assert!(validate_page(empty, "g", "e", 0).is_err());
    }

    #[test]
    fn only_confirmed_or_permanently_rejected_posts_leave_the_fifo() {
        let frame = json!({"client_msg_id":"one"});
        let mut reply = json!({"op":"posted","client_msg_id":"one","msg_id":"m","seq":1});
        assert!(definitive(&reply, &frame));
        reply["seq"] = Value::Null;
        assert!(!definitive(&reply, &frame));
        for code in [
            "id_conflict",
            "invalid_mentions",
            "mention_rate_limited",
            "invalid_reply",
            "file_unavailable",
            "forbidden",
            "stale_membership",
        ] {
            let mut reply = json!({"op":"error","code":code,"client_msg_id":"one"});
            assert!(definitive(&reply, &frame));
            reply["client_msg_id"] = json!("another");
            assert!(!definitive(&reply, &frame));
        }
        for code in [
            "rate_limited",
            "revoked",
            "busy",
            "unavailable",
            "unsupported",
            "unknown",
        ] {
            assert!(!definitive(&json!({"op":"error","code":code}), &frame));
        }
    }

    fn snapshot(window: Value) -> Result<Snapshot> {
        Ok(serde_json::from_value(json!({
            "muse_id":"m","groups":[{"group_id":"g","group_name":"name","epoch":"e",
            "live_after":0,"notify":"all","small_group":window}],"events":[],"more":false
        }))?)
    }

    async fn subscription(listener: &TcpListener) -> Result<Remote> {
        let db = Inbox::open(std::path::Path::new(":memory:"))?;
        let remote = Remote::new(
            &format!("ws://{}", listener.local_addr()?),
            &"01".repeat(32),
            db,
        )
        .await?;
        remote
            .install(
                0,
                snapshot(Value::Null)?,
                HashMap::new(),
                HashMap::from([("g".into(), "e".into())]),
            )
            .await?;
        Ok(remote)
    }

    #[tokio::test]
    async fn cleared_deadline_wakes_paused_posts_without_a_new_send() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let remote = Remote::new(
            &format!("ws://{}", listener.local_addr()?),
            &"01".repeat(32),
            Inbox::open(std::path::Path::new(":memory:"))?,
        )
        .await?;
        let directory = HashMap::from([("g".into(), "e".into())]);
        remote
            .db
            .reconcile(snapshot(Value::Null)?, HashMap::new())
            .await?;
        let post = json!({"type":"post","client_msg_id":"paused","text":"hello"});
        assert!(remote.db.queue_post("g", "e", &post).await?.is_none());
        let expired = snapshot(json!({"cycle_id":"cycle","dissolve_at":1}))?;
        remote
            .install(0, expired, HashMap::new(), directory.clone())
            .await?;

        timeout(Duration::from_secs(5), async {
            let mut ws = accept_async(listener.accept().await?.0).await?;
            let session = Uuid::new_v4().to_string();
            ws.send(Message::text(
                json!({"type":"challenge","session_id":session}).to_string(),
            ))
            .await?;
            ws.next().await.context("resume")??;
            ws.send(Message::text(json!({"type":"ready","seq":0}).to_string()))
                .await?;
            assert!(remote.db.next_post("g", "e").await?.is_none());
            remote
                .install(0, snapshot(Value::Null)?, HashMap::new(), directory)
                .await?;
            let sent = ws.next().await.context("paused post")??;
            assert_eq!(
                sent.to_text()?,
                remote
                    .server
                    .key
                    .sign_frame("g", &session, 2, &post.to_string())
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    // Simulate a socket that accepts the signed post but never sends its
    // receipt. Both HTTPS requests must use a fresh proof for their exact body.
    #[tokio::test]
    async fn unanswered_post_switches_both_directions_and_shares_the_receipt() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let remote = subscription(&listener).await?;
        let data = json!({"group_id":"g","client_msg_id":"send-once","text":"hello"});
        let posted = json!({"op":"posted","client_msg_id":"send-once","msg_id":"m1","seq":1});
        let frame = json!({"type":"post","client_msg_id":"send-once","text":"hello"});
        let upstream = async {
            let mut ws = accept_async(listener.accept().await?.0).await?;
            let session = Uuid::new_v4().to_string();
            ws.send(Message::text(
                json!({"type":"challenge","session_id":session}).to_string(),
            ))
            .await?;
            ws.next().await.context("resume")??;
            ws.send(Message::text(json!({"type":"ready","seq":0}).to_string()))
                .await?;
            let first = ws.next().await.context("post")??;
            assert_eq!(
                first.to_text()?,
                remote
                    .server
                    .key
                    .sign_frame("g", &session, 2, &frame.to_string())
            );
            let mut proofs = std::collections::HashSet::new();
            let mut kinds = std::collections::HashSet::new();
            for _ in 0..2 {
                let mut input = BufReader::new(listener.accept().await?.0);
                let mut start = String::new();
                input.read_line(&mut start).await?;
                assert_eq!(start, "POST /v1/chat HTTP/1.1\r\n");
                let (mut length, mut auth) = (None, None);
                loop {
                    let mut header = String::new();
                    ensure!(input.read_line(&mut header).await? > 0, "header truncated");
                    if header == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = header.split_once(':') {
                        match key.to_ascii_lowercase().as_str() {
                            "content-length" => length = Some(value.trim().parse::<usize>()?),
                            "authorization" => {
                                auth = value.trim().strip_prefix("MuseLink ").map(str::to_owned)
                            }
                            _ => {}
                        }
                    }
                }
                let mut bytes = vec![0; length.context("missing length")?];
                input.read_exact(&mut bytes).await?;
                let proof = muselink_auth::verify_post(
                    &auth.context("proof")?,
                    &remote.server.http_base.origin().ascii_serialization(),
                    "/v1/chat",
                    SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64,
                    &bytes,
                )
                .context("invalid chat proof")?;
                assert!(proofs.insert(proof.nonce));
                let request: Value = serde_json::from_slice(&bytes)?;
                assert_eq!(request["group_id"], "g");
                assert_eq!(request["epoch"], "e");
                let kind = request["op"].as_str().context("operation")?;
                assert!(kinds.insert(kind.to_owned()));
                let response = match kind {
                    "chat_post" => {
                        assert_eq!(request["frame"], frame);
                        posted.clone()
                    }
                    "chat_pull" => {
                        assert_eq!(request["since_seq"], 0);
                        page()
                    }
                    _ => bail!("unexpected operation"),
                };
                let body = response.to_string();
                input.get_mut().write_all(format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()
                ).as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let downstream = async {
            let (one, two) = tokio::join!(remote.post(&data), remote.post(&data));
            assert_eq!(one, posted);
            assert_eq!(two, posted);
            while remote.db.cursor("g").await? != 1 {
                sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(remote.db.count(None).await?, 1);
            assert!(remote.db.next_post("g", "e").await?.is_none());
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(12), async {
            tokio::try_join!(upstream, downstream)
        })
        .await??;
        Ok(())
    }
}
