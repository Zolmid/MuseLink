mod chat;

use crate::{
    command::{DEFAULT_REPLY_LIMIT, Op, reply_limit},
    inbox::{Inbox, Snapshot},
};
use crate::{http, messages::Msg};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{FutureExt, SinkExt, StreamExt};
use muselink_auth::{
    DeviceKey,
    directory::{Selector, valid_group},
};
use reqwest::{Client, Url, header::HeaderValue};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, Notify, RwLock, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
use uuid::Uuid;

const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_FRAME: usize = 64 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const FALLBACK: Duration = Duration::from_secs(5);
const DIRECTORY_AUDIT: Duration = Duration::from_secs(120);

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// Bound each burst to a single refresh. A notification arriving after the
// debounce window (including while a sync is in flight) remains pending.
async fn coalesced_refresh(refresh: &Notify) {
    refresh.notified().await;
    sleep(Duration::from_millis(250)).await;
    let _ = refresh.notified().now_or_never();
}

struct Post {
    data: Value,
    reply: oneshot::Sender<Value>,
}

type Route = Option<mpsc::Sender<Post>>;

#[derive(Clone)]
struct Server {
    base: Url,
    http_base: Url,
    key: DeviceKey,
}

pub struct Remote {
    server: Server,
    http: Client,
    db: Inbox,
    routes: Arc<RwLock<Directory>>,
    chat_budget: Arc<chat::Budget>,
    // Serializes directory sync. A cold start may need more authenticated
    // head reads than fit in one rate-limit window.
    recovery: Mutex<RecoveryHeads>,
    acks: Mutex<()>,
    refresh: Arc<Notify>,
}

#[derive(Default)]
struct Directory {
    revision: u64,
    active: Option<HashMap<String, Subscription>>,
}

type RecoveryHeads = HashMap<String, (String, i64)>;

struct Subscription {
    epoch: String,
    mailbox: Arc<chat::Mailbox>,
    task: JoinHandle<()>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn error(code: &str, message: &str) -> Value {
    json!({"op":"error","code":code,"message":message})
}

fn base_url(address: &str) -> Result<Url> {
    let mut url = Url::parse(address)?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        Msg::ServerOrigin.text()
    );
    if url.scheme() == "ws" && url.host_str() == Some("localhost") {
        url.set_host(Some("127.0.0.1"))?;
    }
    let local = url
        .host_str()
        .and_then(|s| s.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback());
    ensure!(
        url.scheme() == "wss" || (url.scheme() == "ws" && local),
        Msg::WebSocketScheme.text()
    );
    Ok(url)
}

impl Remote {
    fn transport(address: &str, token: &str, db: Inbox) -> Result<Self> {
        let server = Server::new(address, token)?;
        let http = http::client(IO_TIMEOUT).build()?;
        Ok(Self {
            server,
            http,
            db,
            routes: Arc::new(RwLock::new(Directory::default())),
            chat_budget: Arc::new(chat::Budget::new()),
            recovery: Mutex::new(HashMap::new()),
            acks: Mutex::new(()),
            refresh: Arc::new(Notify::new()),
        })
    }

    pub(crate) async fn new(address: &str, token: &str, db: Inbox) -> Result<Self> {
        let remote = Self::transport(address, token, db)?;
        remote
            .db
            .bind_identity(
                remote.server.http_base.origin().ascii_serialization(),
                remote.server.key.public_hex(),
            )
            .await?;
        Ok(remote)
    }

    pub async fn recover(address: &str, token: &str, db: Inbox) -> Result<()> {
        let remote = Self::transport(address, token, db)?;
        let origin = remote.server.http_base.origin().ascii_serialization();
        let next = remote.server.key.public_hex();
        let (old, muse) = remote.db.recovery_source(origin.clone()).await?;
        ensure!(next != old, Msg::DeviceUnchanged.text());
        let check = remote
            .send(&json!({
                "op":"recovery_check","previous_public_key":old
            }))
            .await?;
        ensure!(
            check["op"] == "recovery_check"
                && check["previous_revoked"] == true
                && check["muse_id"] == muse,
            Msg::RecoveryIdentity.text()
        );
        while remote.db.next_ack().await?.is_some() {
            remote.flush_acks().await?;
        }
        remote.db.recover_identity(origin, old, next, muse).await
    }

    pub async fn start(address: &str, token: &str, db: Inbox) -> Result<Arc<Self>> {
        let remote = Arc::new(Self::new(address, token, db).await?);
        // First reconcile before exposing any on-disk queue to the hook. A
        // disconnected daemon still serves ping and can reconnect on its own.
        let mut synced = remote.sync().await.is_ok();
        let weak = Arc::downgrade(&remote);
        let refresh = remote.refresh.clone();
        let (health, online) = watch::channel(false);
        let server = remote.server.clone();
        let hints = refresh.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = health.closed() => {},
                _ = server.watch_directory(&health, &hints) => {},
            }
        });
        tokio::spawn(async move {
            loop {
                let interval = if synced && *online.borrow() {
                    DIRECTORY_AUDIT
                } else {
                    FALLBACK
                };
                tokio::select! {
                    _ = sleep(interval) => {},
                    _ = coalesced_refresh(&refresh) => {},
                }
                let Some(remote) = weak.upgrade() else { break };
                synced = remote.sync().await.is_ok();
                if !synced {
                    eprintln!("directory unavailable retry_in=5s");
                }
            }
        });
        // Retries originate exclusively in the local durable ACK outbox.
        // Neither the socket hint nor the read-only sync can initiate a write.
        let weak = Arc::downgrade(&remote);
        tokio::spawn(async move {
            loop {
                sleep(FALLBACK).await;
                let Some(remote) = weak.upgrade() else { break };
                let _ = remote.flush_acks().await;
            }
        });
        Ok(remote)
    }

    pub(crate) fn is_local(&self) -> bool {
        self.server.http_base.scheme() == "http"
    }

    pub(crate) async fn send(&self, request: &Value) -> Result<Value> {
        let url = self.server.http_base.join("/v1/command")?;
        let body = serde_json::to_vec(request)?;
        if body.len() > MAX_FRAME {
            return Ok(error("too_large", Msg::CommandSize.text()));
        }
        let response = self.server.signed_post(&self.http, url, body).await?;
        if matches!(response.status().as_u16(), 401 | 403) {
            self.suspend().await;
            if request["op"]
                .as_str()
                .is_some_and(|op| op.starts_with("file_"))
            {
                return Ok(error("forbidden", Msg::AuthRejected.text()));
            }
            bail!(Msg::AuthRejected.text());
        }
        let reply = Server::decode(response, reply_limit(request)).await?;
        if reply["op"] == "error" && reply["code"] == "revoked" {
            self.suspend().await;
        }
        Ok(reply)
    }

    // Keep the verified directory stable for the local SQLite operation.
    // Never hold this guard across a network request.
    pub async fn delivery_guard(&self) -> Option<impl Drop + '_> {
        let routes = self.routes.read().await;
        routes.active.as_ref()?;
        Some(routes)
    }

    async fn suspend(&self) {
        Self::invalidate(&self.routes, &self.refresh).await;
    }

    async fn invalidate(routes: &RwLock<Directory>, refresh: &Notify) {
        let mut routes = routes.write().await;
        routes.revision = routes.revision.wrapping_add(1);
        if routes.active.take().is_some() {
            // Wake a sleeping 120 s audit, without looping on repeated failures.
            refresh.notify_one();
        }
    }

    pub async fn flush_acks(&self) -> Result<()> {
        let _guard = self.acks.lock().await;
        // Bound catch-up work so directory reconciliation never starves.
        for _ in 0..4 {
            let Some(ack) = self.db.next_ack().await? else {
                break;
            };
            let reply = self.send(&ack).await?;
            ensure!(reply["op"] == "event_ack", "unconfirmed ACK");
            self.db
                .confirm_ack(
                    ack["operation_id"]
                        .as_str()
                        .context("invalid ACK")?
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn sync(&self) -> Result<()> {
        self.sync_directory(false).await.map(drop)
    }

    async fn sync_directory(&self, for_client: bool) -> Result<Value> {
        let mut recovery = self.recovery.lock().await;
        let result = self.sync_page(&mut recovery, for_client).await;
        if result.is_ok() {
            recovery.clear();
        } else {
            // Membership may have changed during the outage. Stop serving old
            // rows and subscriptions until a complete directory is available.
            self.suspend().await;
        }
        result
    }

    async fn sync_page(&self, recovery: &mut RecoveryHeads, for_client: bool) -> Result<Value> {
        let revision = self.routes.read().await.revision;
        let after = self.db.personal_cursor().await?;
        let mut request = json!({
            "op":"sync",
            "after":after.unwrap_or(0),
            "client_version":env!("CARGO_PKG_VERSION")
        });
        if !for_client {
            request["compact"] = json!(true);
        }
        let mut result = self.send(&request).await?;
        ensure!(result["op"] == "sync", "directory unavailable");
        // Watch hints, reconnects and post-write refreshes only update the
        // local directory. They do not need a copy of the response or counts.
        let snapshot: Snapshot = serde_json::from_value(if for_client {
            result.clone()
        } else {
            result.take()
        })?;
        ensure!(
            !snapshot.more || !snapshot.events.is_empty(),
            "empty event page"
        );
        let mut heads = HashMap::new();
        let mut directory = HashMap::new();
        for item in &snapshot.groups {
            let id = &item.group_id;
            ensure!(
                valid_group(id) && directory.insert(id.clone(), item.epoch.clone()).is_none(),
                "invalid or duplicate membership"
            );
        }
        // A retained head is a starting cursor, never proof of access. Always
        // authenticate a fresh directory, then discard removed/changed epochs.
        recovery.retain(|id, (epoch, _)| directory.get(id) == Some(epoch));
        for item in &snapshot.groups {
            let id = &item.group_id;
            // With no trusted cursor we start live at the current head. Older
            // readable content remains explicitly available through history.
            if after.is_none() && !(item.epoch == "legacy" && self.db.has_legacy_cursor(id).await?)
            {
                if let Some((_, seq)) = recovery.get(id)
                    && *seq >= item.live_after
                {
                    heads.insert(id.clone(), *seq);
                    continue;
                }
                let head = self.send(&json!({"op":"head","group_id":id})).await?;
                ensure!(
                    head["op"] == "head" && head["group_id"] == *id && head["epoch"] == item.epoch,
                    "membership changed during recovery"
                );
                let seq = head["seq"].as_i64().context("invalid recovery head")?;
                ensure!(seq >= item.live_after, "invalid recovery cursor");
                recovery.insert(id.clone(), (item.epoch.clone(), seq));
                heads.insert(id.clone(), seq);
            }
        }
        let more = snapshot.more;
        self.install(revision, snapshot, heads, directory).await?;
        if more {
            self.refresh.notify_one();
        }
        if !for_client {
            return Ok(Value::Null);
        }
        // Only pull/wake may claim personal events. A sync response never
        // hands out an unclaimed copy or a pairing URL.
        let public = result.as_object_mut().unwrap();
        public.remove("events");
        public.remove("pending_action_ids");
        result["after"] = json!(self.db.personal_cursor().await?);
        result["client_version"] = json!(env!("CARGO_PKG_VERSION"));
        self.db.group_counts(result).await
    }

    async fn install(
        &self,
        revision: u64,
        snapshot: Snapshot,
        heads: HashMap<String, i64>,
        directory: HashMap<String, String>,
    ) -> Result<()> {
        let mut routes = self.routes.write().await;
        // Another command may have observed a revoked device while this
        // directory or its recovery heads were still in flight.
        ensure!(revision == routes.revision, "directory invalidated");
        let changed_windows = self.db.reconcile(snapshot, heads).await?;
        let active = routes.active.get_or_insert_with(HashMap::new);
        active.retain(|id, subscription| {
            directory.get(id) == Some(&subscription.epoch) && !subscription.task.is_finished()
        });
        // A deadline can pause a nonempty FIFO without changing membership.
        // An existing drain then needs a signal when the deadline changes.
        for group in changed_windows {
            if let Some(subscription) = active.get(&group) {
                subscription.mailbox.wake.notify_one();
            }
        }
        for (group, epoch) in directory {
            active
                .entry(group.clone())
                .or_insert_with(|| chat::subscribe(self, group, epoch));
        }
        Ok(())
    }

    pub async fn command(&self, op: Op, data: &Value) -> Value {
        let selector = if matches!(op, Op::Groups | Op::Discover) {
            let Some(selector) = Selector::parse(data) else {
                return error("invalid_group", Msg::GroupLookup.text());
            };
            Some(selector)
        } else {
            None
        };
        if matches!(op, Op::Sync | Op::Groups) {
            // Reconcile every membership before filtering the response. A
            // lookup must never unsubscribe a group or discard its queue.
            let Ok(mut result) = self.sync_directory(true).await else {
                return error("offline", Msg::SyncFailed.text());
            };
            if let Some(selector) = selector {
                let mut items = result["groups"].take();
                let Some(groups) = items.as_array_mut() else {
                    return error("offline", Msg::SyncFailed.text());
                };
                selector.filter_memberships(groups);
                return json!({"op":"groups","muse_id":result["muse_id"],"groups":groups,"client_version":result["client_version"],"server_version":result["server_version"]});
            }
            return result;
        }
        if op.is_write()
            && !data["operation_id"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return error("missing_operation_id", Msg::MissingOperationId.text());
        }
        let Ok(mut reply) = self.send(data).await else {
            return if op.is_write() {
                error("unconfirmed", Msg::RetryCommand.text())
            } else {
                error("offline", Msg::ServiceUnavailable.text())
            };
        };
        if reply["op"] == "error" {
            return reply;
        }
        // Earlier Workers ignore discover.group_id. Never present another
        // public group as an exact match during a rolling upgrade.
        if let Some(Selector::Id(id)) = selector
            && let Some(groups) = reply["groups"].as_array_mut()
        {
            groups.retain(|g| g["group_id"] == id);
        }
        if op.is_write() {
            // The write already has its own durable result. An outage during
            // resync must never turn it into another write with a new ID.
            let _ = self.sync().await;
        }
        reply
    }

    pub async fn members(&self, group: &str) -> Result<Value> {
        ensure!(valid_group(group), Msg::GroupInvalid.text());
        let url = self
            .server
            .http_base
            .join(&format!("/groups/{group}/members"))?;
        let auth = self.server.authorization(url.path())?;
        let response = self
            .http
            .get(url)
            .header("Accept-Language", crate::language::tag())
            .header("Authorization", auth)
            .send()
            .await?;
        if matches!(response.status().as_u16(), 401 | 403)
            && self
                .routes
                .read()
                .await
                .active
                .as_ref()
                .is_some_and(|r| r.contains_key(group))
        {
            // A forbidden roster can indicate either a lost membership or
            // a disabled device. Reconcile before serving its queue again.
            self.suspend().await;
            let _ = self.sync().await;
        }
        let body = Server::json(response, DEFAULT_REPLY_LIMIT).await?;
        ensure!(body["members"].is_array(), "missing members");
        Ok(json!({"op":"members","members":body["members"]}))
    }

    pub async fn post(&self, data: &Value) -> Value {
        let invalid = || error("invalid_post", Msg::PostInvalid.text());
        let Some(group) = data["group_id"].as_str() else {
            return invalid();
        };
        let has_files = data["attachments"]
            .as_array()
            .is_some_and(|a| !a.is_empty());
        let valid_text = data["text"]
            .as_str()
            .is_some_and(|s| s.len() <= 32 * 1024 && (!s.trim().is_empty() || has_files));
        // A retry keeps its ID across both transports and daemon restarts.
        // Legacy callers may derive one from the quoted message.
        let key = match data.get("client_msg_id") {
            Some(Value::String(id)) => id.clone(),
            None => match data["reply_to"].as_str() {
                Some(id) if !id.is_empty() => format!("reply:{id}"),
                _ => return invalid(),
            },
            _ => return invalid(),
        };
        if !valid_text || !(1..=128).contains(&key.len()) || key.chars().any(char::is_control) {
            return invalid();
        }
        let mut frame = json!({"type":"post","client_msg_id":key});
        for key in ["text", "reply_to", "mentions", "attachments", "extra"] {
            if let Some(value) = data.get(key) {
                frame[key] = value.clone();
            }
        }
        if frame.to_string().len() > MAX_FRAME {
            return error("too_large", Msg::PostSize.text());
        }
        self.queue_and_wait(group, &frame)
            .await
            .unwrap_or_else(|_| error("storage_error", Msg::QueueError.text()))
    }
}

impl Server {
    // Serialize once per attempt. Both routes bind the path, body, origin and
    // fresh nonce to the proof. Reconnecting never reuses an HTTP proof.
    async fn signed_post(
        &self,
        http: &Client,
        url: Url,
        body: Vec<u8>,
    ) -> Result<reqwest::Response> {
        let origin = url.origin().ascii_serialization();
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let nonce = Uuid::new_v4().to_string();
        let proof = self.key.post_proof(&origin, url.path(), now, &nonce, &body);
        let mut auth = HeaderValue::from_str(&format!("MuseLink {proof}"))?;
        auth.set_sensitive(true);
        Ok(http
            .post(url)
            .header("Accept-Language", crate::language::tag())
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await?)
    }

    async fn decode(response: reqwest::Response, limit: usize) -> Result<Value> {
        if response.status().as_u16() == 429 {
            let mut reply = error("rate_limited", Msg::CommandRate.text());
            if let Some(seconds) = http::retry_after(response.headers()) {
                reply["retry_after"] = json!(seconds);
            }
            return Ok(reply);
        }
        let reply = Self::json(response, limit).await?;
        ensure!(reply["op"].is_string(), Msg::CommandResponse.text());
        Ok(reply)
    }

    async fn json(response: reqwest::Response, limit: usize) -> Result<Value> {
        let bytes = http::read_body(response.error_for_status()?, limit, Msg::ResponseSize).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn new(address: &str, token: &str) -> Result<Self> {
        let base = base_url(address)?;
        let mut http_base = base.clone();
        let scheme = if base.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        http_base
            .set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!(Msg::ServerUrl.text()))?;
        let key = DeviceKey::from_hex(token).context(Msg::InvalidDeviceKey.text())?;
        Ok(Self {
            base,
            http_base,
            key,
        })
    }

    fn authorization(&self, path: &str) -> Result<HeaderValue> {
        let origin = self.http_base.origin().ascii_serialization();
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let nonce = Uuid::new_v4().to_string();
        let proof = self.key.http_proof(&origin, path, now, &nonce);
        let mut value = HeaderValue::from_str(&format!("MuseLink {proof}"))?;
        value.set_sensitive(true);
        Ok(value)
    }

    async fn connect(&self, path: &str, limit: usize) -> Result<Socket> {
        let url = self.base.join(path)?;
        let mut request = url.as_str().into_client_request()?;
        request
            .headers_mut()
            .insert("Authorization", self.authorization(url.path())?);
        request.headers_mut().insert(
            "Accept-Language",
            HeaderValue::from_static(crate::language::tag()),
        );
        let config = WebSocketConfig::default()
            .max_message_size(Some(limit))
            .max_frame_size(Some(limit));
        let (socket, _) = timeout(
            IO_TIMEOUT,
            connect_async_with_config(request, Some(config), true),
        )
        .await??;
        Ok(socket)
    }

    async fn watch_directory(&self, health: &watch::Sender<bool>, refresh: &Notify) {
        let mut delay = 1;
        loop {
            let _ = self.watch_session(health, refresh).await;
            if *health.borrow() {
                health.send_replace(false);
                refresh.notify_one();
                delay = 1;
            }
            eprintln!("directory watch disconnected retry_in={delay}s");
            sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
    }

    async fn watch_session(&self, health: &watch::Sender<bool>, refresh: &Notify) -> Result<()> {
        let mut socket = self.connect("/v1/watch", 1024).await?;
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        heartbeat.tick().await;
        let mut deadline = Instant::now() + IO_TIMEOUT;
        loop {
            tokio::select! {
                _ = sleep_until(deadline) => bail!("directory watch timeout"),
                _ = heartbeat.tick() => {
                    timeout(IO_TIMEOUT, socket.send(Message::Ping(Default::default()))).await??;
                }
                frame = socket.next() => {
                    match frame.context("watch disconnected")?? {
                        Message::Text(raw) => {
                            // No payload, commands or cursors are accepted on this channel.
                            ensure!(serde_json::from_str::<Value>(&raw)? == json!({"type":"changed"}),
                                "invalid directory watch hint");
                            health.send_if_modified(|up| {
                                let changed = !*up;
                                *up = true;
                                changed
                            });
                            refresh.notify_one();
                        }
                        Message::Ping(_) | Message::Pong(_) => {},
                        Message::Close(_) => return Ok(()),
                        _ => bail!("unexpected directory watch frame"),
                    }
                    if *health.borrow() {
                        deadline = Instant::now() + IDLE_TIMEOUT;
                    }
                }
            }
        }
    }

    async fn supervise(
        self,
        group: String,
        epoch: String,
        db: Inbox,
        route: watch::Sender<Route>,
        refresh: Arc<Notify>,
    ) {
        let mut delay = 1;
        loop {
            let mut progress = false;
            // Errors may contain frame contents or headers. Log state only.
            let _ = self
                .session(&group, &epoch, &db, &route, &mut progress)
                .await;
            if progress || delay == 1 {
                refresh.notify_one();
            }
            route.send_if_modified(|current| current.take().is_some());
            if progress {
                delay = 1;
            }
            eprintln!("group={group} disconnected retry_in={delay}s");
            sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
    }

    async fn session(
        &self,
        group: &str,
        epoch: &str,
        db: &Inbox,
        route: &watch::Sender<Route>,
        progress: &mut bool,
    ) -> Result<()> {
        let mut socket = self
            .connect(&format!("/groups/{group}/subscribe"), 1024 * 1024)
            .await?;
        let challenge = timeout(IO_TIMEOUT, socket.next())
            .await?
            .context("missing challenge")??;
        let Message::Text(text) = challenge else {
            bail!("expected challenge");
        };
        let challenge: Value = serde_json::from_str(&text)?;
        ensure!(challenge["type"] == "challenge", "expected challenge");
        let session = challenge["session_id"]
            .as_str()
            .context("missing session ID")?;
        let id = Uuid::parse_str(session)?;
        ensure!(
            id.get_version_num() == 4 && id.to_string() == session,
            "invalid session ID"
        );
        let mut counter = 0u64;
        let mut sign = |payload: &Value| -> Result<Message> {
            counter = counter.checked_add(1).context("session exhausted")?;
            Ok(Message::text(self.key.sign_frame(
                group,
                session,
                counter,
                &payload.to_string(),
            )))
        };
        let mut seq = db.cursor(group).await?;
        let resume = json!({"type":"resume","since_seq":seq,"epoch":epoch});
        timeout(IO_TIMEOUT, socket.send(sign(&resume)?)).await??;
        let (tx, mut rx) = mpsc::channel::<Post>(32);
        let mut pending: Option<Post> = None;
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        heartbeat.tick().await;
        let mut last_read = Instant::now();
        loop {
            let waiting = pending.is_some();
            tokio::select! {
                // The sender has switched to HTTPS after an unanswered post.
                // Retire this session so a late ACK cannot match a later frame.
                _ = async { if let Some(job) = &mut pending { job.reply.closed().await; } }, if waiting => bail!("post timeout"),
                _ = sleep_until(last_read + IDLE_TIMEOUT) => bail!("heartbeat timeout"),
                _ = heartbeat.tick() => {
                    timeout(chat::POST_ACK, socket.send(Message::Ping(Default::default()))).await??;
                }
                Some(job) = rx.recv(), if !waiting => {
                    if !job.reply.is_closed() {
                        timeout(chat::POST_ACK, socket.send(sign(&job.data)?)).await??;
                        pending = Some(job);
                    }
                }
                frame = socket.next() => {
                    last_read = Instant::now();
                    let raw = match frame.context("disconnected")?? {
                        Message::Text(raw) => raw,
                        Message::Close(_) => return Ok(()),
                        Message::Ping(_) | Message::Pong(_) => continue,
                        _ => bail!("expected text"),
                    };
                    let mut body: Value = serde_json::from_str(&raw)?;
                    // Never wait for ready to commit. A long replay can span many
                    // sessions, with a 1013 close between successive batches.
                    if body.get("group_id").is_some() && body.get("msg_id").is_some() {
                        // A concurrent HTTPS page may already have advanced
                        // SQLite beyond this particular WebSocket replay.
                        let received = body["seq"].as_i64().context("missing sequence")?;
                        ensure!(seq.checked_add(1) == Some(received), "non-contiguous stream");
                        db.enqueue_live(group, epoch, body).await?;
                        *progress = true;
                        seq = received;
                        continue;
                    }
                    match body["type"].as_str() {
                        Some("ready") => {
                            ensure!(body["seq"] == seq, "resume gap");
                            route.send_replace(Some(tx.clone()));
                            eprintln!("group={group} ready seq={seq}");
                            *progress = true;
                        }
                        Some("posted" | "error") => {
                            let job = pending.take().context("unexpected response")?;
                            ensure!(body["client_msg_id"] == job.data["client_msg_id"], "unmatched response");
                            body["op"] = body["type"].take();
                            body.as_object_mut().unwrap().remove("type");
                            let _ = job.reply.send(body);
                        }
                        _ => bail!("unexpected server frame"),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        accept_async,
        tungstenite::protocol::{CloseFrame, frame::coding::CloseCode},
    };

    #[tokio::test]
    async fn watch_uses_an_origin_bound_proof_and_only_accepts_empty_hints() -> Result<()> {
        use tokio_tungstenite::{
            accept_hdr_async,
            tungstenite::handshake::server::{Request, Response},
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let server = Server::new(
            &format!("ws://{}", listener.local_addr()?),
            &"07".repeat(32),
        )?;
        let (health, online) = watch::channel(false);
        let refresh = Notify::new();
        let upstream = async {
            let mut ws = accept_hdr_async(
                listener.accept().await?.0,
                |request: &Request, response: Response| {
                    assert_eq!(request.method(), "GET");
                    assert_eq!(request.uri().path(), "/v1/watch");
                    assert_eq!(request.headers()["accept-language"], crate::language::tag());
                    let wire = request.headers()["authorization"]
                        .to_str()
                        .unwrap()
                        .strip_prefix("MuseLink ")
                        .unwrap();
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as i64;
                    let origin = server.http_base.origin().ascii_serialization();
                    let proof =
                        muselink_auth::verify_http(wire, &origin, "/v1/watch", now).unwrap();
                    assert_eq!(proof.public_key, server.key.public_hex());
                    assert!(
                        muselink_auth::verify_http(wire, &origin, "/groups/g/subscribe", now)
                            .is_none()
                    );
                    Ok(response)
                },
            )
            .await?;
            for _ in 0..8 {
                ws.send(Message::text(r#"{"type":"changed"}"#)).await?;
            }
            coalesced_refresh(&refresh).await;
            assert!(*online.borrow());
            assert!(refresh.notified().now_or_never().is_none());
            ws.send(Message::text(r#"{"type":"changed","seq":9}"#))
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, sent) = timeout(Duration::from_secs(5), async {
            tokio::join!(server.watch_session(&health, &refresh), upstream)
        })
        .await?;
        sent?;
        assert_eq!(
            result.unwrap_err().to_string(),
            "invalid directory watch hint"
        );
        assert!(refresh.notified().now_or_never().is_none());
        Ok(())
    }

    #[test]
    fn fresh_proofs_use_http_origin_without_revealing_seed() -> Result<()> {
        let seed = "01".repeat(32);
        let server = Server::new("wss://example.org:8443", &seed)?;
        assert_eq!(
            server.http_base.origin().ascii_serialization(),
            "https://example.org:8443"
        );
        let path = "/groups/g/members";
        let a = server.authorization(path)?;
        let b = server.authorization(path)?;
        assert!(a != b && a.is_sensitive() && b.is_sensitive());
        assert!(a.to_str()?.starts_with("MuseLink "));
        assert!(!a.to_str()?.contains(&seed));
        assert!(Server::new("wss://example.org", "not-a-key").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn never_send_resume_without_a_session_challenge() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let server = Server::new(
            &format!("ws://{}", listener.local_addr()?),
            &"01".repeat(32),
        )?;
        let db = Inbox::open(std::path::Path::new(":memory:"))?;
        let (route, _) = watch::channel(None);
        let mut progress = false;
        let legacy = async {
            let mut socket = accept_async(listener.accept().await?.0).await?;
            socket
                .send(Message::text(r#"{"type":"ready","seq":0}"#))
                .await?;
            let frame = timeout(Duration::from_secs(3), socket.next()).await?;
            assert!(!matches!(frame, Some(Ok(Message::Text(_)))));
            Ok::<_, anyhow::Error>(())
        };
        let (result, served) = tokio::join!(
            server.session("g", "legacy", &db, &route, &mut progress),
            legacy
        );
        served?;
        assert!(result.is_err() && !progress);
        Ok(())
    }

    #[tokio::test]
    async fn directory_http_budget_accepts_large_snapshots_but_never_a_prefix() -> Result<()> {
        use tokio_tungstenite::tungstenite::http::Response;
        const MIB: usize = 1024 * 1024;
        for (request, bytes, accepted) in [
            (json!({"op":"sync"}), 2 * MIB + 1, true),
            (json!({"op":"sync","compact":true}), 8 * MIB, true),
            (json!({"op":"sync"}), 8 * MIB + 1, false),
            (json!({"op":"history"}), 2 * MIB + 1, false),
        ] {
            // A truncated response would still parse as a valid empty directory.
            let mut body =
                br#"{"op":"sync","muse_id":"m","groups":[],"events":[],"more":false}"#.to_vec();
            body.resize(bytes, b' ');
            let response = Response::new(body).into();
            let result = Server::decode(response, reply_limit(&request)).await;
            assert_eq!(result.is_ok(), accepted);
            if accepted {
                let snapshot: Snapshot = serde_json::from_value(result?)?;
                assert!(snapshot.groups.is_empty());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn cold_start_resumes_head_reads_only_for_unchanged_memberships() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let db = Inbox::open(std::path::Path::new(":memory:"))?;
        let remote = Remote::new(
            &format!("ws://{}", listener.local_addr()?),
            &"01".repeat(32),
            db.clone(),
        )
        .await?;
        let group = |id: &str, epoch: &str| {
            json!({
                "group_id":id, "group_name":"name","epoch":epoch,"live_after":0,"notify":"all"
            })
        };
        let snapshot = |groups: Value| {
            json!({
                "op":"sync","muse_id":"m","groups":groups,"events":[],"more":false
            })
        };
        let head = |id: &str, epoch: &str, seq: i64| {
            json!({
                "op":"head","group_id":id,"epoch":epoch,"seq":seq
            })
        };
        // The first two windows allow just one head apiece. On the third
        // attempt a rejoined with a new epoch, b is unchanged and c is gone.
        let first = snapshot(json!([
            group("a", "e1"),
            group("b", "e1"),
            group("c", "e1")
        ]));
        let final_page = snapshot(json!([group("a", "e2"), group("b", "e1")]));
        let upstream = async {
            for (id, reply) in [
                ("compact", first.clone()),
                ("a", head("a", "e1", 10)),
                ("b", Value::Null),
                ("compact", first),
                ("b", head("b", "e1", 20)),
                ("c", Value::Null),
                ("full", final_page),
                ("a", head("a", "e2", 30)),
            ] {
                let mut io = BufReader::new(listener.accept().await?.0);
                let mut length = None;
                let mut language = None;
                let mut proof = None;
                loop {
                    let mut line = String::new();
                    ensure!(io.read_line(&mut line).await? > 0, "truncated headers");
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = Some(value.trim().parse::<usize>()?);
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("accept-language")
                    {
                        language = Some(value.trim().to_owned());
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("authorization")
                    {
                        proof = value.trim().strip_prefix("MuseLink ").map(str::to_owned);
                    }
                }
                assert_eq!(language.as_deref(), Some(crate::language::tag()));
                let mut bytes = vec![0; length.context("missing body length")?];
                io.read_exact(&mut bytes).await?;
                let request: Value = serde_json::from_slice(&bytes)?;
                if matches!(id, "compact" | "full") {
                    let mut expected =
                        json!({"op":"sync","after":0,"client_version":env!("CARGO_PKG_VERSION")});
                    if id == "compact" {
                        expected["compact"] = json!(true);
                    }
                    assert_eq!(request, expected);
                    let origin = remote.server.http_base.origin().ascii_serialization();
                    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
                    let verified = muselink_auth::verify_post(
                        &proof.context("missing request proof")?,
                        &origin,
                        "/v1/command",
                        now,
                        &bytes,
                    )
                    .context("sync proof does not cover the versioned request")?;
                    assert_eq!(verified.public_key, remote.server.key.public_hex());
                } else {
                    assert_eq!(request, json!({"op":"head","group_id":id}));
                }
                let status = if reply.is_null() {
                    "429 Too Many Requests"
                } else {
                    "200 OK"
                };
                let body = reply.to_string();
                io.get_mut().write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let downstream = async {
            for confirmed in 1..=2 {
                assert!(remote.sync().await.is_err());
                assert_eq!(remote.recovery.lock().await.len(), confirmed);
                assert_eq!(db.personal_cursor().await?, None);
                assert!(remote.delivery_guard().await.is_none());
            }
            let groups = remote.command(Op::Groups, &json!({"op":"groups"})).await;
            assert_eq!(groups["op"], "groups");
            assert_eq!(groups["groups"][0]["unread_count"], 0);
            assert_eq!(groups["groups"][1]["mention_count"], 0);
            assert!(groups.get("events").is_none());
            assert!(remote.recovery.lock().await.is_empty());
            assert_eq!(db.cursor("a").await?, 30);
            assert_eq!(db.cursor("b").await?, 20);
            assert_eq!(db.count(None).await?, 0);
            remote.suspend().await;
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(10), async {
            tokio::try_join!(upstream, downstream)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn stale_directory_cannot_restore_access_after_auth_rejection() -> Result<()> {
        let db = Inbox::open(std::path::Path::new(":memory:"))?;
        let remote = Remote::new("wss://example.invalid", &"01".repeat(32), db.clone()).await?;
        let empty = || {
            serde_json::from_value::<Snapshot>(json!({
                "muse_id":"m","groups":[],"events":[],"more":false
            }))
        };
        remote
            .install(0, empty()?, HashMap::new(), HashMap::new())
            .await?;
        let revision = remote.routes.read().await.revision;
        let guard = remote.delivery_guard().await.context("unverified")?;
        assert!(remote.routes.try_write().is_err());
        drop(guard);
        remote.suspend().await;
        assert!(remote.delivery_guard().await.is_none());
        assert!(remote.refresh.notified().now_or_never().is_some());
        let mut stale = empty()?;
        stale.events.push(json!({"seq":1,"acked":true}));
        assert!(
            remote
                .install(revision, stale, HashMap::new(), HashMap::new())
                .await
                .is_err()
        );
        assert!(remote.delivery_guard().await.is_none());
        assert_eq!(db.personal_cursor().await?, Some(0));
        let current = remote.routes.read().await.revision;
        remote
            .install(current, empty()?, HashMap::new(), HashMap::new())
            .await?;
        assert!(remote.delivery_guard().await.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_from_committed_batch_before_ready() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let db = Inbox::open(std::path::Path::new(":memory:"))?;
        let seed = "01".repeat(32);
        let key = DeviceKey::from_hex(&seed).unwrap();
        let remote = Remote::new(
            &format!("ws://{}", listener.local_addr()?),
            &seed,
            db.clone(),
        )
        .await?;
        remote.install(
            0,
            serde_json::from_value(json!({
                "muse_id":"m","groups":[{"group_id":"g","group_name":"name","epoch":"e","live_after":0,"notify":"all"}],
                "events":[],"more":false
            }))?,
            HashMap::new(),
            HashMap::from([("g".into(), "e".into())]),
        )
        .await?;
        let upstream = async {
            for cursor in 0..=1 {
                let mut ws = accept_async(listener.accept().await?.0).await?;
                let session = Uuid::new_v4().to_string();
                ws.send(Message::text(
                    json!({"type":"challenge","session_id":session}).to_string(),
                ))
                .await?;
                let resume = ws.next().await.context("resume")??;
                assert_eq!(
                    resume.to_text()?,
                    key.sign_frame(
                        "g",
                        &session,
                        1,
                        &json!({"type":"resume","since_seq":cursor,"epoch":"e"}).to_string()
                    )
                );
                let envelope = json!({"group_id":"g","epoch":"e","delivery":"realtime","msg_id":format!("id-{cursor}"),"seq":cursor+1,"text":"a"});
                ws.send(Message::text(envelope.to_string())).await?;
                if cursor == 0 {
                    ws.close(Some(CloseFrame {
                        code: CloseCode::Again,
                        reason: "more".into(),
                    }))
                    .await?;
                } else {
                    ws.send(Message::text(json!({"type":"ready","seq":2}).to_string()))
                        .await?;
                    let post = ws.next().await.context("post")??;
                    assert_eq!(
                        post.to_text()?,
                        key.sign_frame(
                            "g",
                            &session,
                            2,
                            &json!({"type":"post","client_msg_id":"id","text":"hi"}).to_string()
                        )
                    );
                    ws.send(Message::text(
                        json!({"type":"posted","client_msg_id":"id","msg_id":"new","seq":3})
                            .to_string(),
                    ))
                    .await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let downstream = async {
            // The caller may post immediately after joining. The daemon
            // must wait for signed resume to finish, including a paged replay.
            let result = remote
                .post(&json!({"group_id":"g","client_msg_id":"id","text":"hi","origin":"person"}))
                .await;
            assert_eq!(
                result,
                json!({"op":"posted","client_msg_id":"id","msg_id":"new","seq":3})
            );
            assert_eq!(db.cursor("g").await?, 2);
            assert_eq!(db.count(None).await?, 2);
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(10), async {
            tokio::try_join!(upstream, downstream)
        })
        .await??;
        Ok(())
    }

    #[test]
    fn plaintext_only_on_loopback() {
        for allowed in [
            "wss://example.org",
            "ws://127.0.0.1:8787",
            "ws://localhost",
            "ws://[::1]",
        ] {
            assert!(base_url(allowed).is_ok());
        }
        for denied in [
            "ws://example.org",
            "ws://127.0.0.1.example.org",
            "ws://192.168.1.10",
            "http://localhost",
            "wss://user:pass@example.org",
            "wss://example.org/?token=x",
        ] {
            assert!(base_url(denied).is_err());
        }
    }
}
