//! HTTPS uses the Room's serialized read and commit paths. The caller's
//! membership epoch is required even when the local cursor is zero.
use super::{
    Device, Frame, MAX_FRAME, Msg, Room, RoomState, Stored, device, failure, last_seq, present,
    snapshot,
};
use crate::control::field;
use serde_json::{Value, json};
use worker::{D1Database, Error, Result, SqlStorage, WebSocket};

const LIVE: &str =
    "SELECT seq, envelope FROM messages WHERE seq > ? AND seq <= ? ORDER BY seq LIMIT ?";
const HTTP_ROWS: i64 = 128;
const HTTP_BYTES: usize = 1024 * 1024;

pub(super) enum Delivery<'a> {
    WebSocket(&'a WebSocket),
    Https(&'a mut Vec<Value>),
}

/// Each transport advances only through the last contiguous item it actually
/// sent. Readable history before admission is never part of a live replay.
pub(super) fn replay(
    sql: &SqlStorage,
    reader: &Device,
    since: i64,
    head: i64,
    mut delivery: Delivery<'_>,
) -> Result<Option<i64>> {
    if !valid_cursor(reader.live_after, since, head) {
        return Ok(None);
    }
    let (limit, max_bytes) = match delivery {
        Delivery::WebSocket(_) => (512, 4 * 1024 * 1024),
        Delivery::Https(_) => (HTTP_ROWS, HTTP_BYTES),
    };
    let rows = sql.exec(LIVE, vec![since.into(), head.into(), limit.into()])?;
    let mut cursor = since;
    let mut bytes = 0;
    for row in rows.next::<Stored>() {
        let row = row?;
        if row.seq != cursor + 1 {
            return Err(Error::RustError("History gap".into()));
        }
        let item = present(sql, row, reader, false)?;
        let wire = item.to_string();
        bytes += wire.len() + 1;
        if bytes > max_bytes {
            break;
        }
        match &mut delivery {
            Delivery::WebSocket(ws) => ws.send_with_str(&wire)?,
            Delivery::Https(page) => page.push(item),
        }
        cursor += 1;
    }
    if cursor == since && cursor < head {
        return Err(Error::RustError("Missing next message".into()));
    }
    Ok(Some(cursor))
}

fn valid_cursor(live_after: i64, since: i64, head: i64) -> bool {
    (live_after..=head).contains(&since)
}

fn post_frame(frame: Value) -> std::result::Result<super::Post, Value> {
    if frame.to_string().len() > MAX_FRAME {
        return Err(failure("message_too_large", Msg::FrameSize));
    }
    match serde_json::from_value(frame) {
        Ok(Frame::Post(post)) => Ok(post),
        _ => Err(failure("invalid_frame", Msg::InvalidFrame)),
    }
}

impl Room {
    pub(super) async fn chat(
        &self,
        state: &mut RoomState,
        db: &D1Database,
        group: &str,
        hash: &str,
        mut body: Value,
    ) -> Result<Value> {
        let sql = self.state.storage().sql();
        match field(&body, "op") {
            "chat_pull" => {
                let Some(reader) = device(db, group, hash).await? else {
                    return Ok(failure("forbidden", Msg::NotMember));
                };
                if body["epoch"] != reader.epoch {
                    return Ok(failure("stale_membership", Msg::StaleMembership));
                }
                let Some(since) = body["since_seq"].as_i64() else {
                    return Ok(failure("invalid_cursor", Msg::OutsideHistory));
                };
                state.initialize(&sql, db, group).await?;
                let head = last_seq(&sql)?;
                let mut messages = Vec::new();
                let Some(next) =
                    replay(&sql, &reader, since, head, Delivery::Https(&mut messages))?
                else {
                    return Ok(failure("invalid_cursor", Msg::OutsideHistory));
                };
                Ok(
                    json!({"op":"chat_pull","group_id":group,"epoch":reader.epoch,
                    "messages":messages,"next_seq":next,"has_more":next<head}),
                )
            }
            "chat_post" => {
                let post = match post_frame(body["frame"].take()) {
                    Ok(post) => post,
                    Err(reason) => return Ok(reason),
                };
                let current = snapshot(db, group).await?;
                let Some(sender) = current.devices.get(hash) else {
                    return Ok(failure("forbidden", Msg::NotMember));
                };
                if body["epoch"] != sender.epoch {
                    return Ok(failure("stale_membership", Msg::StaleMembership));
                }
                state.initialize(&sql, db, group).await?;
                self.post(group, sender, &current, post, db).await
            }
            _ => Ok(failure("unsupported", Msg::Unsupported)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Frame;

    #[test]
    fn post_from_either_transport_has_the_same_receipt_fingerprint() {
        let payload = json!({
            "type":"post","client_msg_id":"same-op","text":"text","reply_to":"previous",
            "mentions":["member"],"attachments":[{"file_ref":format!("f_{}", "1".repeat(32))}],
            "extra":{"clock":42,"a":"a"}
        });
        let Frame::Post(ws) = serde_json::from_str(&payload.to_string()).unwrap() else {
            panic!("post expected")
        };
        let mut http_frame = payload.clone();
        http_frame["attachments"][0]["name"] = json!("display-only");
        let http = post_frame(http_frame).unwrap();
        let hash = |p: &super::super::Post| crate::digest(serde_json::to_vec(p).unwrap());
        assert_eq!(hash(&ws), hash(&http));
        let mut changed = payload;
        changed["text"] = json!("different");
        assert_ne!(hash(&ws), hash(&post_frame(changed).unwrap()));
    }

    #[test]
    fn http_post_requires_a_bounded_post_frame() {
        for bad in [
            Value::Null,
            json!({"type":"resume","since_seq":0}),
            json!({"type":"post","text":"x","client_msg_id":"m","sender":"wrong"}),
        ] {
            assert_eq!(post_frame(bad).err().unwrap()["code"], "invalid_frame");
        }
        let large = json!({"type":"post","text":"x","client_msg_id":"m","extra":{"a":"a".repeat(MAX_FRAME)}});
        assert_eq!(
            post_frame(large).err().unwrap()["code"],
            "message_too_large"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn shared_live_query_pages_from_membership_to_snapshot_without_overlap() -> rusqlite::Result<()>
    {
        use rusqlite::Connection;
        let db = Connection::open_in_memory()?;
        db.execute_batch(super::super::SCHEMA)?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<210)
             INSERT INTO messages(seq,muse_id,origin,client_msg_id,payload_hash,msg_id,envelope)
             SELECT i,'sender','muse',i,'h',i,'{}' FROM n",
        )?;
        let mut query = db.prepare(LIVE)?;
        let mut page = |since, head, limit| {
            query
                .query_map([since, head, limit], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        };
        // A later admission may grant history, but it never reopens live delivery.
        assert!(!valid_cursor(15, 0, 200));
        assert!(valid_cursor(15, 15, 200));
        assert!(valid_cursor(15, 200, 200));
        assert!(!valid_cursor(15, 201, 200));
        let first = page(15, 200, HTTP_ROWS)?;
        assert_eq!(first.len(), HTTP_ROWS as usize);
        assert_eq!(first.first(), Some(&16));
        let mut combined = first;
        combined.extend(page(*combined.last().unwrap(), 200, 512)?);
        assert_eq!(combined, (16..=200).collect::<Vec<_>>());
        assert!(page(200, 200, HTTP_ROWS)?.is_empty());
        assert_eq!(page(200, 210, HTTP_ROWS)?, (201..=210).collect::<Vec<_>>());
        Ok(())
    }
}
