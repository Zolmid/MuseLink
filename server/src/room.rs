use crate::control::err as failure;
use crate::directory::{Device, Snapshot, device, snapshot};
use crate::protocol::{FileMetadata, Frame, MAX_FRAME, MAX_SEQ, Post, valid_file_ref, view};
use crate::{locale::Locale, messages::Msg};
use futures_util::lock::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
use worker::*;

const MAX_WIRE: usize = 96 * 1024;

#[durable_object]
pub struct Room {
    state: State,
    env: Env,
    // D1 awaits let other events enter the object. Keep the boundary used
    // for a grant and the next message sequence in a single serial order.
    serial: Mutex<RoomState>,
}

#[derive(Default)]
struct RoomState {
    storage_initialized: bool,
}

impl RoomState {
    async fn initialize(&mut self, sql: &SqlStorage, db: &D1Database, group: &str) -> Result<()> {
        // A WebSocket can be the first event after a wake or schema upgrade.
        if !self.storage_initialized {
            init_storage(sql, db, group).await?;
            self.storage_initialized = true;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Session {
    group: String,
    hash: String,
    public_key: String,
    session_id: String,
    counter: u64,
    ready: bool,
    #[serde(default)]
    epoch: String,
    #[serde(default)]
    language: String,
}

impl Session {
    fn active_for(&self, current: &Snapshot, group: &str) -> bool {
        self.group == group
            && current
                .devices
                .get(&self.hash)
                .is_some_and(|d| d.epoch == self.epoch)
    }

    fn verify(&mut self, wire: &str) -> Option<String> {
        let next = self.counter.checked_add(1)?;
        let text = muselink_auth::verify_frame(
            &self.public_key,
            &self.group,
            &self.session_id,
            next,
            wire,
        )?;
        self.counter = next;
        Some(text)
    }
}

#[derive(Deserialize)]
struct Position {
    seq: i64,
}

#[derive(Deserialize)]
struct Receipt {
    seq: i64,
    msg_id: String,
    payload_hash: String,
}

#[derive(Deserialize)]
struct Stored {
    seq: i64,
    envelope: String,
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS messages (
        seq INTEGER PRIMARY KEY,
        muse_id TEXT NOT NULL,
        origin TEXT NOT NULL,
        client_msg_id TEXT NOT NULL,
        payload_hash TEXT NOT NULL,
        msg_id TEXT NOT NULL UNIQUE,
        envelope TEXT NOT NULL,
        UNIQUE (muse_id, origin, client_msg_id)
    ) STRICT";

// Only direct, server-resolved attachments grant access. Old messages
// contain display-only references and are deliberately not backfilled.
const FILE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS message_files (
        file_ref TEXT NOT NULL,
        seq INTEGER NOT NULL REFERENCES messages(seq),
        PRIMARY KEY (file_ref,seq)
    ) STRICT, WITHOUT ROWID";
const INDEX_FILE: &str = "INSERT INTO message_files(file_ref,seq) VALUES(?,?)";
const VISIBLE_FILE: &str = "SELECT seq FROM message_files WHERE file_ref=? AND seq>? LIMIT 1";

fn file_visible(sql: &SqlStorage, reference: &str, after: i64) -> Result<bool> {
    Ok(valid_file_ref(reference)
        && !sql
            .exec(VISIBLE_FILE, vec![reference.into(), after.into()])?
            .to_array::<Position>()?
            .is_empty())
}

fn uploaded_here(record: &Value, device: &Device) -> bool {
    record["uploader_muse_id"] == device.sender.muse_id && record["uploader_epoch"] == device.epoch
}

async fn attachments_for_post(
    db: &D1Database,
    sql: &SqlStorage,
    group: &str,
    device: &Device,
    post: &Post,
) -> Result<Option<HashMap<String, FileMetadata>>> {
    let references: Vec<_> = post
        .file_refs()
        .collect::<HashSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect();
    if references.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let rows = crate::files::records(db, group, &references).await?;
    select_files(rows, &references, group, device, |reference| {
        file_visible(sql, reference, device.history_after)
    })
}

fn select_files(
    rows: Vec<Value>,
    references: &[String],
    group: &str,
    device: &Device,
    is_visible: impl Fn(&str) -> Result<bool>,
) -> Result<Option<HashMap<String, FileMetadata>>> {
    let mut files = HashMap::new();
    for record in rows {
        let reference = crate::control::field(&record, "file_ref");
        if record["group_id"] != group
            || !references.iter().any(|r| r == reference)
            || !(uploaded_here(&record, device) || is_visible(reference)?)
        {
            return Ok(None);
        }
        let file: FileMetadata = serde_json::from_value(record)?;
        files.insert(file.file_ref.clone(), file);
    }
    Ok((files.len() == references.len()).then_some(files))
}

// The attachment survives Durable Object hibernation. Old sessions carry
// no language tag and fall back to English.
fn language(ws: &WebSocket) -> Locale {
    session(ws)
        .ok()
        .and_then(|s| Locale::parse(&s.language))
        .unwrap_or_default()
}

fn close(ws: &WebSocket, code: u16, message: Msg) -> Result<()> {
    ws.close(Some(code), Some(message.text(language(ws))))
}

fn error(ws: &WebSocket, code: &str, message: Msg, id: Option<&str>) -> Result<()> {
    let mut body = json!({"type":"error","code":code,"message":message.text(language(ws))});
    if let Some(id) = id.filter(|s| s.len() <= 128) {
        body["client_msg_id"] = json!(id);
    }
    ws.send(&body)
}

fn revoked(ws: &WebSocket) -> Result<()> {
    close(ws, 1008, Msg::AuthExpired)
}

fn session(ws: &WebSocket) -> Result<Session> {
    ws.deserialize_attachment()?
        .ok_or_else(|| Error::RustError("Missing session".into()))
}

fn invalidates_memberships(result: &Value) -> bool {
    matches!(result["op"].as_str(), Some("leave" | "remove" | "dissolve"))
}

impl DurableObject for Room {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            serial: Mutex::new(RoomState::default()),
        }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        let locale = Locale::from_request(&req);
        let group = req.path().trim_start_matches('/').to_owned();
        if !crate::valid_group(&group) {
            return Msg::InvalidGroup.http(locale, 400);
        }
        let mut state = self.serial.lock().await;
        let db = self.env.d1("DB")?;
        // Scheduled calls are constructed on the private binding only.
        // No time or decision is taken from an HTTP request.
        if req.method() == Method::Post
            && req.headers().get("X-Group-Tick")?.as_deref() == Some("1")
        {
            if crate::small_groups::tick(&self.env, &db, &group, &self.state).await? {
                for peer in self.state.get_websockets() {
                    let _ = revoked(&peer);
                }
            }
            return Response::empty();
        }
        let sql = self.state.storage().sql();
        state.initialize(&sql, &db, &group).await?;
        if req.method() == Method::Post {
            // Private binding: the public Worker verified signature and nonce.
            // The binding carries the device hash and a normalized language tag.
            let Some(hash) = req.headers().get("X-Device-Hash")? else {
                return Msg::Forbidden.http(locale, 403);
            };
            let body = req.json::<Value>().await?;
            let head = last_seq(&sql)?;
            let result = match body["op"].as_str() {
                Some("file_readable") => {
                    // Only the private binding from file control can perform
                    // this lookup. Public commands never forward HTTP headers.
                    if req.headers().get("X-File-Access")?.as_deref() != Some("1") {
                        failure("forbidden", Msg::Forbidden)
                    } else if let Some(reader) = device(&db, &group, &hash).await? {
                        let reference = crate::control::field(&body, "file_ref");
                        json!({"readable":file_visible(&sql, reference, reader.history_after)?,
                            "epoch":reader.epoch})
                    } else {
                        json!({"readable":false,"epoch":null})
                    }
                }
                Some("history" | "head") => {
                    let Some(reader) = device(&db, &group, &hash).await? else {
                        return Response::from_json(&failure("forbidden", Msg::NotMember));
                    };
                    if body
                        .get("epoch")
                        .is_some_and(|epoch| epoch != &reader.epoch)
                    {
                        failure("stale_membership", Msg::StaleMembership)
                    } else if body["op"] == "head" {
                        json!({"op":"head","group_id":group,"epoch":reader.epoch,"seq":head})
                    } else {
                        history(&sql, &reader, &body, head)?
                    }
                }
                _ => {
                    let result = crate::control::in_room(
                        &self.env,
                        &group,
                        &hash,
                        &body,
                        head,
                        locale,
                        Some(&self.state),
                    )
                    .await?;
                    // Closing sockets is a best-effort latency optimization. Every
                    // operation, replay and delivery independently rechecks access.
                    if invalidates_memberships(&result) {
                        let peers = self.state.get_websockets();
                        if !peers.is_empty()
                            && let Ok(current) = snapshot(&db, &group).await
                        {
                            for peer in peers {
                                if !session(&peer).is_ok_and(|s| s.active_for(&current, &group)) {
                                    let _ = revoked(&peer);
                                }
                            }
                        }
                    }
                    result
                }
            };
            return Response::from_json(&result);
        }
        let Some(public_key) = req.headers().get("X-Device-Key")? else {
            return Msg::Forbidden.http(locale, 403);
        };
        let hash = crate::digest(public_key.as_bytes());
        let Some(viewer) = device(&db, &group, &hash).await? else {
            return Msg::Forbidden.http(locale, 403);
        };
        let WebSocketPair { client, server } = WebSocketPair::new()?;
        self.state.accept_web_socket(&server);
        let session = Session {
            group,
            hash,
            public_key,
            epoch: viewer.epoch,
            language: locale.tag().into(),
            session_id: Uuid::new_v4().to_string(),
            counter: 0,
            ready: false,
        };
        server.serialize_attachment(&session)?;
        server.send(&json!({"type":"challenge","session_id":session.session_id}))?;
        Response::from_websocket(client)
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        let mut state = self.serial.lock().await;
        if self.dispatch(&ws, message, &mut state).await.is_err() {
            // Never reveal internal errors or acknowledge ambiguous writes. Retries
            // with the same client_msg_id recover the original committed receipt.
            let _ = error(&ws, "unavailable", Msg::RetryConnection, None);
            let _ = close(&ws, 1011, Msg::Unavailable);
        }
        Ok(())
    }

    async fn websocket_close(&self, ws: WebSocket, code: usize, _: String, _: bool) -> Result<()> {
        if code != 1006 {
            let _ = ws.close(None, None::<&str>);
        }
        Ok(())
    }

    async fn websocket_error(&self, ws: WebSocket, _: Error) -> Result<()> {
        let _ = close(&ws, 1011, Msg::SocketError);
        Ok(())
    }
}

impl Room {
    async fn dispatch(
        &self,
        ws: &WebSocket,
        message: WebSocketIncomingMessage,
        state: &mut RoomState,
    ) -> Result<()> {
        let WebSocketIncomingMessage::String(wire) = message else {
            return close(ws, 1003, Msg::JsonText);
        };
        if wire.len() > MAX_WIRE {
            return close(ws, 1009, Msg::SignedFrameSize);
        }
        // Reserve this connection's counter before the first async operation.
        // Even a signed but invalid application request consumes its counter.
        let mut s = session(ws)?;
        let Some(text) = s.verify(&wire) else {
            return close(ws, 1008, Msg::SignedFrame);
        };
        ws.serialize_attachment(&s)?;
        if text.len() > MAX_FRAME {
            return close(ws, 1009, Msg::FrameSize);
        }
        if !self
            .env
            .rate_limiter("LIMITER")?
            .limit(format!("frames:{}", s.hash))
            .await?
            .success
        {
            error(ws, "rate_limited", Msg::RetryLater, None)?;
            return close(ws, 1013, Msg::RateLimited);
        }
        let Ok(frame) = serde_json::from_str::<Frame>(&text) else {
            let value = serde_json::from_str::<serde_json::Value>(&text).ok();
            let id = value.as_ref().and_then(|v| v["client_msg_id"].as_str());
            return error(ws, "invalid_frame", Msg::InvalidFrame, id);
        };
        let db = self.env.d1("DB")?;
        state
            .initialize(&self.state.storage().sql(), &db, &s.group)
            .await?;
        match frame {
            Frame::Resume { since_seq, epoch } => {
                let Some(viewer) = device(&db, &s.group, &s.hash).await? else {
                    return revoked(ws);
                };
                if s.epoch != viewer.epoch || epoch.as_deref().unwrap_or("legacy") != s.epoch {
                    return revoked(ws);
                }
                if s.ready {
                    return error(ws, "already_ready", Msg::AlreadyReady, None);
                }
                self.resume(ws, s, &viewer, since_seq)
            }
            Frame::Post(post) => {
                let id = Some(post.client_msg_id.as_str());
                if !s.ready {
                    return error(ws, "not_ready", Msg::ResumeFirst, id);
                }
                if !post.valid() {
                    return error(ws, "invalid_post", Msg::InvalidPost, id);
                }
                let current = snapshot(&db, &s.group).await?;
                let Some(sender) = current.devices.get(&s.hash).filter(|d| d.epoch == s.epoch)
                else {
                    return revoked(ws);
                };
                self.post(ws, &s.group, sender, &current, post, &db).await
            }
        }
    }

    fn resume(&self, ws: &WebSocket, mut s: Session, viewer: &Device, since: i64) -> Result<()> {
        let sql = self.state.storage().sql();
        let high = last_seq(&sql)?;
        if !(viewer.live_after..=high).contains(&since) {
            return error(ws, "invalid_cursor", Msg::OutsideHistory, None);
        }
        let rows = sql.exec(
            "SELECT seq, envelope FROM messages WHERE seq > ? ORDER BY seq LIMIT 512",
            vec![since.into()],
        )?;
        let mut cursor = since;
        let mut bytes = 0;
        for row in rows.next::<Stored>() {
            let row = row?;
            if row.seq != cursor + 1 {
                return Err(Error::RustError("History gap".into()));
            }
            let wire = present(&sql, row, viewer, false)?.to_string();
            ws.send_with_str(&wire)?;
            cursor += 1;
            bytes += wire.len();
            if bytes >= 4 * 1024 * 1024 {
                break;
            }
        }
        // Bound the send buffer for offline devices. They persist each frame
        // before advancing their cursor and reconnect to continue if needed.
        if cursor < high {
            return close(ws, 1013, Msg::ResumeSequence);
        }
        ws.send(&json!({"type":"ready","seq":cursor}))?;
        s.ready = true;
        ws.serialize_attachment(s)
    }

    async fn post(
        &self,
        ws: &WebSocket,
        group: &str,
        device: &Device,
        current: &Snapshot,
        post: Post,
        db: &D1Database,
    ) -> Result<()> {
        let storage = self.state.storage();
        let sql = storage.sql();
        let fingerprint = crate::digest(serde_json::to_vec(&post)?);
        let id = post.client_msg_id.as_str();
        let muse = device.sender.muse_id.as_str();
        let origin = device.origin.as_str();
        // A retry uses its original receipt even if the file has expired.
        let existing = sql
            .exec(
                "SELECT seq,msg_id,payload_hash FROM messages
                 WHERE muse_id=? AND origin=? AND client_msg_id=?",
                vec![muse.into(), origin.into(), id.into()],
            )?
            .to_array::<Receipt>()?;
        let posted = |seq: i64, msg_id: &str| {
            ws.send(&json!({"type":"posted","client_msg_id":id,"msg_id":msg_id,"seq":seq}))
        };
        if let Some(receipt) = existing.first() {
            if receipt.seq <= device.live_after {
                return error(ws, "stale_membership", Msg::Rejoin, Some(id));
            }
            if receipt.payload_hash != fingerprint {
                return error(ws, "id_conflict", Msg::ReuseMessage, Some(id));
            }
            // Check replay before mutable mention/quote rules. Retrying an
            // already accepted message cannot emit another notification.
            return posted(receipt.seq, &receipt.msg_id);
        }
        if !post.valid_mentions(device, &current.members) {
            return error(ws, "invalid_mentions", Msg::Mentions, Some(id));
        }
        let Some(files) = attachments_for_post(db, &sql, group, device, &post).await? else {
            return error(ws, "file_unavailable", Msg::FileUnavailable, Some(id));
        };
        // No async boundary from here through fan-out. The storage output gate
        // keeps outbound frames from leaving before SQLite commits the write.
        let quote = match post.reply_to.as_deref() {
            Some(target) => {
                let Some(quoted) = lookup(&sql, target, device.history_after)? else {
                    return error(ws, "invalid_reply", Msg::Reply, Some(id));
                };
                Some(serde_json::from_str::<Value>(&quoted.envelope)?)
            }
            None => None,
        };
        let seq = last_seq(&sql)? + 1;
        if seq > MAX_SEQ {
            return Err(Error::RustError("Sequence exhausted".into()));
        }
        let msg_id = Uuid::new_v4();
        let now = String::from(js_sys::Date::new_0().to_iso_string());
        let Some(envelope) = post.envelope(device, group, seq, msg_id, &now, &files) else {
            return error(ws, "message_too_large", Msg::SerializedSize, Some(id));
        };
        let accepted = storage.transaction_sync(|| {
            if post.mentions_all()
                && sql
                    .exec(
                        "UPDATE room_meta SET last_all=unixepoch()
                 WHERE singleton=1 AND last_all <= unixepoch()-60",
                        None,
                    )?
                    .rows_written()
                    == 0
            {
                return Ok(false);
            }
            sql.exec(
                "INSERT INTO messages(seq,muse_id,origin,client_msg_id,payload_hash,msg_id,envelope)
                 VALUES (?,?,?,?,?,?,?)",
                vec![seq.into(), muse.into(), origin.into(), id.into(), fingerprint.as_str().into(),
                    msg_id.to_string().into(), envelope.as_str().into()],
            )?;
            for reference in files.keys() {
                sql.exec(INDEX_FILE, vec![reference.as_str().into(), seq.into()])?;
            }
            Ok(true)
        })?;
        if !accepted {
            return error(ws, "mention_rate_limited", Msg::MentionLimit, Some(id));
        }
        let message: Value = serde_json::from_str(&envelope)?;
        for peer in self.state.get_websockets() {
            let Ok(other) = session(&peer) else {
                let _ = revoked(&peer);
                continue;
            };
            if !other.active_for(current, group) {
                let _ = revoked(&peer);
                continue;
            }
            let recipient = &current.devices[&other.hash];
            if other.ready && recipient.live_after < seq {
                let projected = view(message.clone(), quote.as_ref(), recipient, "", false);
                if peer.send_with_str(projected.to_string()).is_err() {
                    let _ = close(&peer, 1011, Msg::ReconnectResume);
                }
            }
        }
        crate::plaza::posted(&self.state, &self.env, group, device);
        posted(seq, &msg_id.to_string())
    }
}

const META_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS room_meta (
        singleton INTEGER PRIMARY KEY CHECK (singleton=1),
        legacy_name TEXT NOT NULL,
        last_all INTEGER NOT NULL DEFAULT 0
    ) STRICT";

// v0.1 envelopes had no group_name. Before the first rename capture the
// known name once, preserving historical bytes and retry fingerprints.
async fn init_storage(sql: &SqlStorage, db: &D1Database, group: &str) -> Result<()> {
    sql.exec(SCHEMA, None)?;
    sql.exec(FILE_SCHEMA, None)?;
    sql.exec(META_SCHEMA, None)?;
    if sql
        .exec("SELECT 1 AS seq FROM room_meta WHERE singleton=1", None)?
        .to_array::<Position>()?
        .is_empty()
    {
        let name = if last_seq(sql)? == 0 {
            String::new()
        } else {
            db.prepare("SELECT group_name FROM chat_groups WHERE group_id=?")
                .bind(&[group.into()])?
                .first::<String>(Some("group_name"))
                .await?
                .ok_or_else(|| Error::RustError("Missing group".into()))?
        };
        sql.exec(
            "INSERT INTO room_meta(singleton,legacy_name) VALUES(1,?)",
            vec![name.into()],
        )?;
    }
    Ok(())
}

const LOOKUP: &str = "SELECT seq,envelope FROM messages WHERE msg_id=? AND seq>?";
const HISTORY: &str =
    "SELECT seq,envelope FROM messages WHERE seq>? AND seq<=? ORDER BY seq DESC LIMIT ?";

fn lookup(sql: &SqlStorage, id: &str, after: i64) -> Result<Option<Stored>> {
    Ok(sql
        .exec(LOOKUP, vec![id.into(), after.into()])?
        .to_array::<Stored>()?
        .pop())
}

fn present(sql: &SqlStorage, row: Stored, reader: &Device, history: bool) -> Result<Value> {
    if !reader.can_read(row.seq) || (!history && row.seq <= reader.live_after) {
        return Err(Error::RustError("Outside membership grant".into()));
    }
    let message: Value = serde_json::from_str(&row.envelope)?;
    let quote = match message["reply_to"].as_str() {
        None => None,
        Some(id) => lookup(sql, id, reader.history_after)?
            .map(|quoted| serde_json::from_str::<Value>(&quoted.envelope))
            .transpose()?,
    };
    #[derive(Deserialize)]
    struct Meta {
        legacy_name: String,
    }
    let legacy = if message.get("group_name").is_none() {
        sql.exec("SELECT legacy_name FROM room_meta WHERE singleton=1", None)?
            .one::<Meta>()?
            .legacy_name
    } else {
        String::new()
    };
    Ok(view(message, quote.as_ref(), reader, &legacy, history))
}

fn history(sql: &SqlStorage, reader: &Device, body: &Value, head: i64) -> Result<Value> {
    let invalid = || failure("invalid_history", Msg::HistoryArguments);
    let limit = match body.get("limit") {
        None => 25,
        Some(n) => match n.as_i64().filter(|n| (1..=50).contains(n)) {
            Some(n) => n,
            None => return Ok(invalid()),
        },
    };
    let max = match body.get("before_seq") {
        None => head,
        Some(n) => match n.as_i64().filter(|n| (1..=MAX_SEQ).contains(n)) {
            Some(n) => head.min(n - 1),
            None => return Ok(invalid()),
        },
    };
    if let Some(target) = body.get("msg_id") {
        let Some(id) = target.as_str().filter(|s| (1..=128).contains(&s.len())) else {
            return Ok(invalid());
        };
        if body.get("before_seq").is_some() {
            return Ok(invalid());
        }
        let Some(row) = lookup(sql, id, reader.history_after)? else {
            return Ok(failure("not_found", Msg::InvisibleMessage));
        };
        return Ok(
            json!({"op":"history","messages":[present(sql,row,reader,true)?],"next_before_seq":null}),
        );
    }
    let rows = sql.exec(
        HISTORY,
        vec![reader.history_after.into(), max.into(), (limit + 1).into()],
    )?;
    let mut page = Vec::new();
    let mut next = None;
    let mut bytes = 0;
    for row in rows.next::<Stored>() {
        let row = row?;
        if page.len() == limit as usize {
            next = page.last().map(|msg: &Value| msg["seq"].clone());
            break;
        }
        let item = present(sql, row, reader, true)?;
        bytes += item.to_string().len() + 1;
        if bytes > MAX_FRAME - 512 {
            let Some(last) = page.last() else {
                return Ok(failure("message_too_large", Msg::LargeMessage));
            };
            next = Some(last["seq"].clone());
            break;
        }
        page.push(item);
    }
    Ok(json!({"op":"history","messages":page,"next_before_seq":next}))
}

fn last_seq(sql: &SqlStorage) -> Result<i64> {
    Ok(sql
        .exec("SELECT COALESCE(MAX(seq),0) AS seq FROM messages", None)?
        .one::<Position>()?
        .seq)
}

#[cfg(test)]
mod tests {
    use super::Session;
    use muselink_auth::DeviceKey;

    #[test]
    fn post_needs_an_active_upload_or_readable_reference_for_every_file() {
        use serde_json::json;
        let reader = serde_json::from_value(json!({
            "token_hash":"h","origin":"muse","muse_id":"m","person_id":"p",
            "muse_name":"m","person_name":"p","epoch":"now","group_name":"g",
            "history_after":2,"live_after":5,"notify":"all"
        }))
        .unwrap();
        let a = format!("f_{}", "1".repeat(32));
        let b = format!("f_{}", "2".repeat(32));
        let row = |reference: &str, uploader: &str, epoch: &str| {
            json!({
                "file_ref":reference,"name":"notes","mime":"text/plain","size":4,"sha256":"0".repeat(64),
                "uploader_muse_id":uploader,"uploader_epoch":epoch,"group_id":"g"
            })
        };
        let files = |rows| {
            super::select_files(rows, &[a.clone(), b.clone()], "g", &reader, |reference| {
                Ok(reference == b)
            })
            .unwrap()
        };
        let own = row(&a, "m", "now");
        let shared = row(&b, "other", "old");
        assert!(files(vec![shared.clone(), own.clone()]).is_some());
        assert!(files(vec![own.clone()]).is_none());
        assert!(files(vec![own.clone(), own.clone()]).is_none());
        assert!(files(vec![row(&a, "other", "now"), shared.clone()]).is_none());
        assert!(files(vec![row(&a, "m", "previous"), shared.clone()]).is_none());
        let mut elsewhere = shared;
        elsewhere["group_id"] = json!("other");
        assert!(files(vec![own, elsewhere]).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn file_grants_commit_with_the_message_and_use_the_history_boundary() -> rusqlite::Result<()> {
        use super::{FILE_SCHEMA, INDEX_FILE, SCHEMA, VISIBLE_FILE};
        use rusqlite::{Connection, OptionalExtension, params};
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch(FILE_SCHEMA)?;
        let insert = "INSERT INTO messages VALUES(?1,'m','muse',?2,'digest',?2,?3)";
        let f = format!("f_{}", "a".repeat(32));
        let has = |db: &Connection, after: i64| -> rusqlite::Result<bool> {
            Ok(db
                .query_row(VISIBLE_FILE, params![f, after], |r| r.get::<_, i64>(0))
                .optional()?
                .is_some())
        };
        {
            let tx = db.transaction()?;
            tx.execute(insert, params![1, "first", "{}"])?;
            tx.execute(INDEX_FILE, params![f, 1])?;
            assert!(has(&tx, 0)?);
            tx.rollback()?;
        }
        assert!(!has(&db, 0)?);
        db.execute(insert, params![1, "first", "{}"])?;
        db.execute(INDEX_FILE, params![f, 1])?;
        db.execute(insert, params![2, "quote", r#"{"reply_to":"first"}"#])?;
        db.execute_batch(FILE_SCHEMA)?;
        assert!(has(&db, 0)?);
        assert!(!has(&db, 1)?);
        db.execute(insert, params![3, "shared", "{}"])?;
        db.execute(INDEX_FILE, params![f, 3])?;
        assert!(has(&db, 2)?);
        assert!(!has(&db, 3)?);
        Ok(())
    }

    #[test]
    fn only_membership_endings_require_a_socket_sweep() {
        for op in ["leave", "remove", "dissolve"] {
            assert!(super::invalidates_memberships(
                &serde_json::json!({"op":op})
            ));
        }
        for op in [
            "error",
            "invite_audit",
            "update",
            "preferences",
            "join",
            "transfer_accept",
        ] {
            assert!(!super::invalidates_memberships(
                &serde_json::json!({"op":op})
            ));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn upgraded_log_keeps_message_ids_and_enforces_exact_read_boundary() -> rusqlite::Result<()> {
        use super::{HISTORY, LOOKUP, META_SCHEMA, SCHEMA};
        use rusqlite::{Connection, OptionalExtension, params};
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        for seq in 1..=5 {
            let id = format!("m{seq}");
            db.execute(
                "INSERT INTO messages VALUES(?1,'m','muse',?2,'digest',?2,'{}')",
                params![seq, id],
            )?;
        }
        db.execute_batch(SCHEMA)?;
        db.execute_batch(META_SCHEMA)?;
        db.execute(
            "INSERT INTO room_meta(singleton,legacy_name) VALUES(1,'legacy')",
            [],
        )?;
        let page = |after: i64, upper: i64, limit: i64| -> rusqlite::Result<Vec<i64>> {
            db.prepare(HISTORY)?
                .query_map(params![after, upper, limit], |r| r.get(0))?
                .collect()
        };
        let detail = |after: i64, id: &str| -> rusqlite::Result<Option<i64>> {
            db.query_row(LOOKUP, params![id, after], |r| r.get(0))
                .optional()
        };
        assert_eq!(page(5, 5, 10)?, Vec::<i64>::new());
        assert_eq!(page(3, 5, 10)?, vec![5, 4]);
        assert_eq!(page(0, 5, 2)?, vec![5, 4]);
        assert_eq!(page(0, 3, 3)?, vec![3, 2, 1]);
        assert_eq!(detail(3, "m3")?, None);
        assert_eq!(detail(3, "m4")?, Some(4));
        assert_eq!(detail(0, "missing")?, None);
        assert!(
            db.execute(
                "INSERT INTO messages VALUES(6,'m','muse','m4','digest','new','{}')",
                []
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn same_device_after_rejoin_does_not_revive_a_socket() {
        use crate::directory::{Device, Snapshot};
        use serde_json::json;
        let mut session = Session {
            group: "g".into(),
            hash: "h".into(),
            public_key: "p".into(),
            session_id: "s".into(),
            counter: 5,
            ready: true,
            epoch: "v1".into(),
            language: String::new(),
        };
        let reader: Device = serde_json::from_value(json!({
            "token_hash":"h","origin":"muse","muse_id":"m","person_id":"p",
            "muse_name":"m","person_name":"p","epoch":"v2","group_name":"g",
            "history_after":2,"live_after":5,"notify":"all"
        }))
        .unwrap();
        let mut current = Snapshot {
            devices: [("h".into(), reader)].into_iter().collect(),
            members: ["m".into()].into_iter().collect(),
        };
        assert!(!session.active_for(&current, "g"));
        session.epoch = "v2".into();
        assert!(session.active_for(&current, "g"));
        assert!(!session.active_for(&current, "other"));
        current.devices.clear();
        assert!(!session.active_for(&current, "g"));
    }

    #[test]
    fn restored_session_accepts_only_the_next_signed_message() {
        let key = DeviceKey::from_hex(&"11".repeat(32)).unwrap();
        let mut session = Session {
            group: "g".into(),
            public_key: key.public_hex(),
            hash: crate::digest(key.public_hex()),
            session_id: "session-A".into(),
            counter: 0,
            ready: false,
            epoch: "test".into(),
            language: "zh-CN".into(),
        };
        let body = r#"{"type":"resume","since_seq":0}"#;
        let first = key.sign_frame("g", "session-A", 1, body);
        let second = key.sign_frame("g", "session-A", 2, body);
        assert!(session.verify(&second).is_none());
        assert_eq!(session.verify(&first).as_deref(), Some(body));
        let attachment = serde_json::to_vec(&session).unwrap();
        let mut restored: Session = serde_json::from_slice(&attachment).unwrap();
        assert_eq!(restored.language, "zh-CN");
        let mut legacy = serde_json::to_value(&restored).unwrap();
        legacy.as_object_mut().unwrap().remove("language");
        assert!(
            serde_json::from_value::<Session>(legacy)
                .unwrap()
                .language
                .is_empty()
        );
        assert!(restored.verify(&first).is_none());
        assert!(
            restored
                .verify(&key.sign_frame("g", "session-B", 2, body))
                .is_none()
        );
        assert_eq!(restored.counter, 1);
        assert_eq!(restored.verify(&second).as_deref(), Some(body));
        assert_eq!(restored.counter, 2);
    }
}
