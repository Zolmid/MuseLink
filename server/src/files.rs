//! D1 stores references and authorization. Object bytes travel directly to R2.
mod cleanup;

use crate::{
    control::{Tx, field, id, now, one, rows},
    locale::Locale,
    protocol::valid_file_ref,
    r2::{Part, Store},
};
use serde_json::{Value, json};
use worker::{D1Database, Env, Method, Request, RequestInit, Result};

pub(crate) async fn records(
    db: &D1Database,
    group: &str,
    references: &[String],
) -> Result<Vec<Value>> {
    rows(
        db,
        "SELECT f.* FROM file_refs f JOIN live_groups g USING(group_id)
      WHERE f.group_id=?1 AND file_ref IN (SELECT value FROM json_each(?2))
        AND (pinned=1 OR expires_at>unixepoch())",
        &[group, &serde_json::to_string(references)?],
    )
    .await
}

pub(crate) const LIMITS: &str = include_str!("file_limits.json");
const LINK_TTL: u32 = 900;

fn failure(locale: Locale, code: &str) -> Value {
    let message = match code {
        "forbidden" => locale.pick("File access denied", "无权访问该文件"),
        "upload_expired" => locale.pick("Upload session expired", "上传会话已过期"),
        "file_unavailable" => locale.pick("File unavailable", "文件不存在或已过期"),
        "storage_unavailable" => locale.pick("Storage temporarily unavailable", "文件存储暂不可用"),
        "file_too_large" => locale.pick("File exceeds current size limit", "文件超过当前大小上限"),
        "parts_incomplete" => {
            locale.pick("Incomplete or inconsistent parts", "分片不全或大小不一致")
        }
        _ => locale.pick("Invalid file parameters", "文件参数无效"),
    };
    json!({"op":"error","code":code,"message":message})
}

fn number(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or(0)
}

fn valid_sha(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn leaf(name: &str) -> Option<&str> {
    let name = name.rsplit(['/', '\\']).next()?.trim();
    (!matches!(name, "" | "." | "..") && name.len() <= 255 && !name.chars().any(char::is_control))
        .then_some(name)
}

fn portion(size: u64, chunk: u64, part: u64) -> Option<(u64, u64)> {
    if chunk == 0 || part == 0 || part > size.div_ceil(chunk).max(1) {
        return None;
    }
    let offset = (part - 1) * chunk;
    Some((offset, chunk.min(size - offset)))
}

fn complete_set(parts: &[Part], size: u64, chunk: u64) -> bool {
    chunk > 0
        && parts.len() as u64 == size.div_ceil(chunk).max(1)
        && parts.iter().enumerate().all(|(i, p)| {
            p.part_number as usize == i + 1
                && portion(size, chunk, p.part_number as u64)
                    .is_some_and(|(_, bytes)| bytes == p.size)
        })
}

fn urls(store: &Store, tx: &Tx<'_>, item: &Value, chunk: u64, upload: bool) -> Result<Value> {
    let Some(parts) = tx.body["parts"]
        .as_array()
        .filter(|a| (1..=32).contains(&a.len()))
    else {
        return Ok(failure(tx.locale, "invalid_file"));
    };
    let size = number(item, "size");
    let key = format!("files/{}", field(item, "sha256"));
    let current = now();
    let ttl = if !upload && item["pinned"] == 1 {
        LINK_TTL
    } else {
        (number(item, "expires_at").saturating_sub(current as u64)).min(LINK_TTL as u64) as u32
    };
    if ttl == 0 {
        return Ok(failure(
            tx.locale,
            if upload {
                "upload_expired"
            } else {
                "file_unavailable"
            },
        ));
    }
    let mut results = Vec::new();
    for part in parts {
        let n = part.as_u64().unwrap_or(0);
        let Some((offset, length)) = portion(size, chunk, n) else {
            return Ok(failure(tx.locale, "invalid_file"));
        };
        let url = if upload {
            store.put_url(&key, field(item, "multipart"), n as u32, length, ttl)?
        } else if length > 0 {
            store.get_url(&key, offset, offset + length - 1, ttl)?
        } else {
            return Ok(failure(tx.locale, "invalid_file"));
        };
        results.push(json!({"part_number":n,"url":url}));
    }
    Ok(json!({"op":tx.body["op"],"urls":results,"expires_at":current+ttl as i64}))
}

async fn member(tx: &Tx<'_>, group: &str) -> Result<Option<Value>> {
    one(
        tx.db,
        "SELECT m.epoch,g.owner_muse_id FROM memberships m JOIN live_groups g USING(group_id)
        WHERE m.group_id=? AND m.muse_id=?",
        &[group, tx.actor],
    )
    .await
}

fn public_file(row: &Value) -> Value {
    let mut view = row.clone();
    let obj = view.as_object_mut().expect("file metadata");
    obj.remove("uploader_epoch");
    obj.remove("uploader_muse_id");
    view["uploader"] = json!({"muse_id":row["uploader_muse_id"],"person_id":row["person_id"]});
    view.as_object_mut().unwrap().remove("person_id");
    view["pinned"] = json!(row["pinned"] == 1);
    if view["pinned"] == true {
        view["expires_at"] = Value::Null;
    }
    view
}

// A collector can remove an expired reference while its Room awaits D1.
// Fence the operation receipt with the original deadline, including for a
// no-op pin or a deduplication hit that does not write a new reference.
fn file_deadline(row: &Value) -> Option<i64> {
    (row["pinned"] != 1).then(|| row["expires_at"].as_i64().unwrap_or_default())
}

fn guard_file(tx: &mut Tx<'_>, row: &Value) {
    if let Some(deadline) = file_deadline(row) {
        tx.valid_until(deadline);
    }
}

async fn active(db: &D1Database, reference: &str) -> Result<Option<Value>> {
    one(db,"SELECT f.*,u.person_id FROM file_refs f JOIN muses u ON u.muse_id=f.uploader_muse_id
           JOIN live_groups g USING(group_id) WHERE f.file_ref=? AND (f.pinned=1 OR f.expires_at>unixepoch())",&[reference]).await
}

// Message visibility lives in the source Room. This is a private call, never
// a public endpoint accepting caller-provided identity headers.
async fn readable(env: &Env, hash: &str, tx: &Tx<'_>, file: &Value, epoch: &str) -> Result<bool> {
    if file["uploader_muse_id"] == tx.actor && file["uploader_epoch"] == epoch {
        return Ok(true);
    }
    let group = field(file, "group_id");
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_body(Some(
        json!({"op":"file_readable","file_ref":file["file_ref"]})
            .to_string()
            .into(),
    ));
    let mut request = Request::new_with_init(&format!("https://room.internal/{group}"), &init)?;
    request.headers_mut()?.set("X-Device-Hash", hash)?;
    request.headers_mut()?.set("X-File-Access", "1")?;
    let mut response = env
        .durable_object("ROOMS")?
        .get_by_name(group)?
        .fetch_with_request(request)
        .await?;
    let result = response.json::<Value>().await?;
    Ok(result["readable"] == true && result["epoch"] == epoch)
}

async fn reference(
    tx: &mut Tx<'_>,
    group: &str,
    epoch: &str,
    meta: &Value,
    ttl: u64,
) -> Result<Value> {
    let reference = id("f");
    if field(tx.body, "op") == "file_forward" {
        // The read occurred in another Room. Recheck its reference and the same
        // membership generation inside the transaction that creates the copy.
        tx.sql(
            "INSERT INTO file_forward_guard(source_ref,muse_id,epoch) VALUES(?,?,?)",
            &[
                field(meta, "file_ref"),
                tx.actor,
                field(meta, "source_epoch"),
            ],
        )?;
    }
    let size = number(meta, "size").to_string();
    let created = now();
    let expires = created + ttl as i64;
    let actor = tx.actor;
    let person = one(
        tx.db,
        "SELECT person_id FROM muses WHERE muse_id=?",
        &[actor],
    )
    .await?
    .unwrap_or_default();
    tx.sql("INSERT INTO file_refs(file_ref,sha256,name,mime,detected_mime,size,group_id,uploader_muse_id,uploader_epoch,created_at,expires_at)
      VALUES(?,?,?,?,?,?,?,?,?,?,?)",&[&reference,field(meta,"sha256"),field(meta,"name"),field(meta,"mime"),
        field(meta,"detected_mime"),&size,group,actor,epoch,&created.to_string(),&expires.to_string()])?;
    Ok(
        json!({"file_ref":reference,"name":meta["name"],"mime":meta["mime"],"detected_mime":meta["detected_mime"],
        "size":meta["size"],"sha256":meta["sha256"],"group_id":group,"created_at":created,"expires_at":expires,
        "pinned":false,"uploader":{"muse_id":actor,"person_id":person["person_id"]}}),
    )
}

async fn manage(env: &Env, hash: &str, tx: &mut Tx<'_>, limits: &Value) -> Result<Value> {
    let op = field(tx.body, "op");
    let r = field(tx.body, "file_ref");
    if !valid_file_ref(r) {
        return Ok(failure(tx.locale, "invalid_file"));
    }
    let Some(item) = active(tx.db, r).await? else {
        return Ok(failure(tx.locale, "file_unavailable"));
    };
    let source = field(&item, "group_id");
    let Some(me) = member(tx, source).await? else {
        return Ok(failure(tx.locale, "forbidden"));
    };
    let owner = me["owner_muse_id"] == tx.actor;
    let ttl = number(limits, "default_ttl_days") * 86400;
    if matches!(op, "file_pin" | "file_delete") {
        if tx.group != source
            || !(owner || (op == "file_delete" && item["uploader_muse_id"] == tx.actor))
        {
            return Ok(failure(tx.locale, "forbidden"));
        }
        guard_file(tx, &item);
        if op == "file_delete" {
            tx.sql("DELETE FROM file_refs WHERE file_ref=?", &[r])?;
            return Ok(json!({"op":op,"deleted":true,"file_ref":r}));
        }
        let Some(pin) = tx.body["pinned"].as_bool() else {
            return Ok(failure(tx.locale, "invalid_file"));
        };
        let mut view = public_file(&item);
        if view["pinned"] != pin {
            let expiry = now() + ttl as i64;
            tx.sql(
                "UPDATE file_refs SET pinned=?,expires_at=? WHERE file_ref=?",
                &[if pin { "1" } else { "0" }, &expiry.to_string(), r],
            )?;
            view["pinned"] = json!(pin);
            view["expires_at"] = if pin { Value::Null } else { json!(expiry) };
        }
        return Ok(json!({"op":op,"file":view}));
    }
    if op == "file_forward" && source == tx.group {
        return Ok(failure(tx.locale, "invalid_file"));
    }
    if !readable(env, hash, tx, &item, field(&me, "epoch")).await? {
        return Ok(failure(tx.locale, "forbidden"));
    }
    let chunk = number(limits, "chunk_size_bytes");
    if op == "file_forward" {
        let Some(target) = member(tx, tx.group).await? else {
            return Ok(failure(tx.locale, "forbidden"));
        };
        let mut meta = item.clone();
        meta["source_epoch"] = me["epoch"].clone();
        let file = reference(tx, tx.group, field(&target, "epoch"), &meta, ttl).await?;
        return Ok(json!({"op":op,"file":file}));
    }
    if op == "file_info" {
        return Ok(json!({"op":op,"file":public_file(&item),"chunk_size_bytes":chunk}));
    }
    urls(&Store::new(env)?, tx, &item, chunk, false)
}

fn storage(locale: Locale) -> Value {
    failure(locale, "storage_unavailable")
}

async fn start(env: &Env, tx: &mut Tx<'_>, limits: &Value) -> Result<Value> {
    let b = tx.body;
    let Some(me) = member(tx, tx.group).await? else {
        return Ok(failure(tx.locale, "forbidden"));
    };
    let epoch = field(&me, "epoch");
    let Some(name) = leaf(field(b, "name")) else {
        return Ok(failure(tx.locale, "invalid_file"));
    };
    let sha = field(b, "sha256");
    let Some(size) = b["size"].as_u64() else {
        return Ok(failure(tx.locale, "invalid_file"));
    };
    let chunk = number(limits, "chunk_size_bytes");
    if size > number(limits, "max_file_size_bytes")
        || size.div_ceil(chunk).max(1) > number(limits, "max_parts")
    {
        let mut error = failure(tx.locale, "file_too_large");
        error["file_limits"] = limits.clone();
        return Ok(error);
    }
    let mime = b["mime"].as_str().unwrap_or("application/octet-stream");
    let detected = b["detected_mime"]
        .as_str()
        .unwrap_or("application/octet-stream");
    if !valid_sha(sha)
        || [mime, detected]
            .iter()
            .any(|m| m.is_empty() || m.len() > 256 || m.chars().any(char::is_control))
    {
        return Ok(failure(tx.locale, "invalid_file"));
    }
    let args = [sha, tx.group, tx.actor, epoch];
    if let Some(object) = one(
        tx.db,
        "SELECT size,ready,collecting FROM file_objects WHERE sha256=?",
        &[sha],
    )
    .await?
    {
        if object["size"] != size {
            return Ok(failure(tx.locale, "invalid_file"));
        }
        if object["collecting"] == 1 {
            return Ok(storage(tx.locale));
        }
        if object["ready"] == 1 {
            // A hash hit creates no new R2 object. Do not reveal other groups,
            // uploader names or filenames when making a fresh reference.
            if let Some(row)=one(tx.db,"SELECT f.*,u.person_id FROM file_refs f JOIN muses u ON u.muse_id=f.uploader_muse_id
                WHERE f.sha256=? AND f.group_id=? AND f.uploader_muse_id=? AND f.uploader_epoch=?
                 AND (pinned=1 OR expires_at>unixepoch()) ORDER BY f.created_at DESC LIMIT 1",&args).await? {
                guard_file(tx, &row);
                return Ok(json!({"op":"file_start","file":public_file(&row)}));
            }
            let meta =
                json!({"name":name,"sha256":sha,"size":size,"mime":mime,"detected_mime":detected});
            let file = reference(
                tx,
                tx.group,
                epoch,
                &meta,
                number(limits, "default_ttl_days") * 86400,
            )
            .await?;
            return Ok(json!({"op":"file_start","file":file}));
        }
        if let Some(mut session)=one(tx.db,"SELECT upload_id,expires_at,chunk_size_bytes FROM file_uploads
            WHERE sha256=? AND group_id=? AND uploader_muse_id=? AND uploader_epoch=? AND file_ref IS NULL AND cancelled=0 AND expires_at>unixepoch() LIMIT 1",&args).await?{
            tx.valid_until(number(&session, "expires_at") as i64);
            session["op"]=json!("file_start");
            return Ok(session);
        }
    }
    let store = Store::new(env)?;
    let Ok(native) = store.create(&format!("files/{sha}")).await else {
        return Ok(storage(tx.locale));
    };
    let upload = id("up");
    let expires = now() + number(limits, "session_ttl_seconds") as i64;
    tx.sql(
        "INSERT OR IGNORE INTO file_objects(sha256,size) VALUES(?,?)",
        &[sha, &size.to_string()],
    )?;
    tx.sql("INSERT INTO file_uploads(upload_id,multipart,sha256,size,group_id,uploader_muse_id,uploader_epoch,
        name,mime,detected_mime,chunk_size_bytes,expires_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
        &[&upload,&native,sha,&size.to_string(),tx.group,tx.actor,epoch,name,mime,detected,&chunk.to_string(),&expires.to_string()])?;
    Ok(json!({"op":"file_start","upload_id":upload,"expires_at":expires,"chunk_size_bytes":chunk}))
}

async fn session(env: &Env, tx: &mut Tx<'_>, limits: &Value) -> Result<Value> {
    let op = field(tx.body, "op");
    let upload = field(tx.body, "upload_id");
    let Some(row) = one(
        tx.db,
        "SELECT * FROM file_uploads WHERE upload_id=? AND uploader_muse_id=?",
        &[upload, tx.actor],
    )
    .await?
    else {
        return Ok(failure(tx.locale, "upload_expired"));
    };
    let group = field(&row, "group_id");
    let epoch = field(&row, "uploader_epoch");
    let sha = field(&row, "sha256");
    let key = format!("files/{sha}");
    let native = field(&row, "multipart");
    if op == "file_abort" {
        if row["file_ref"].is_string() {
            return Ok(failure(tx.locale, "invalid_file"));
        }
        // The same durable cancellation path handles departures and expiry.
        // Never abort R2 before D1 has committed the decision.
        tx.sql(cleanup::CANCEL_UPLOAD, &[upload, tx.actor])?;
        return Ok(json!({"op":op,"cancelled":true}));
    }
    if !member(tx, group)
        .await?
        .is_some_and(|m| m["epoch"] == epoch)
    {
        return Ok(failure(tx.locale, "forbidden"));
    }
    if let Some(r) = row["file_ref"].as_str() {
        return Ok(match active(tx.db, r).await? {
            Some(item) => {
                guard_file(tx, &item);
                json!({"op":op,"file":public_file(&item)})
            }
            None => failure(tx.locale, "file_unavailable"),
        });
    }
    if row["cancelled"] == 1 || number(&row, "expires_at") <= now() as u64 {
        return Ok(failure(tx.locale, "upload_expired"));
    }
    let chunk = number(&row, "chunk_size_bytes");
    let size = number(&row, "size");
    let store = Store::new(env)?;
    if op == "file_sign" {
        return urls(&store, tx, &row, chunk, true);
    }
    let parts = store.parts(&key, native).await;
    if op == "file_parts" {
        return Ok(match parts {
            Ok(parts) => {
                json!({"op":op,"parts":parts,"chunk_size_bytes":chunk,"expires_at":row["expires_at"]})
            }
            Err(_) if store.head(&key).await.ok().flatten() == Some(size) => {
                json!({"op":op,"status":"uploaded"})
            }
            Err(_) => storage(tx.locale),
        });
    }
    if let Ok(parts) = &parts {
        if !complete_set(parts, size, chunk) {
            return Ok(failure(tx.locale, "parts_incomplete"));
        }
        // If-None-Match protects a concurrently completed object. A retry can
        // find the object after Complete succeeded but before D1 committed.
        if store.complete(&key, native, parts).await.is_err() {
            if store.head(&key).await.ok().flatten() != Some(size) {
                return Ok(storage(tx.locale));
            }
            store.abort(&key, native).await?;
        }
    }
    if store.head(&key).await.ok().flatten() != Some(size) {
        return Ok(storage(tx.locale));
    }
    tx.valid_until(number(&row, "expires_at") as i64);
    tx.sql(
        "UPDATE file_objects SET ready=1 WHERE sha256=? AND collecting=0",
        &[sha],
    )?;
    let file = reference(
        tx,
        group,
        epoch,
        &row,
        number(limits, "default_ttl_days") * 86400,
    )
    .await?;
    tx.sql(
        "UPDATE file_uploads SET file_ref=? WHERE upload_id=?",
        &[field(&file, "file_ref"), upload],
    )?;
    Ok(json!({"op":op,"file":file}))
}

pub(crate) async fn handle(env: &Env, hash: &str, tx: &mut Tx<'_>) -> Result<Value> {
    let limits: Value = serde_json::from_str(LIMITS)?;
    match field(tx.body, "op") {
        "file_limits" => Ok(json!({"op":"file_limits","file_limits":limits})),
        "file_start" => start(env, tx, &limits).await,
        "file_parts" | "file_sign" | "file_complete" | "file_abort" => {
            session(env, tx, &limits).await
        }
        _ => manage(env, hash, tx, &limits).await,
    }
}

// Reads enforce expiry independently of cleanup. Keep a claim on failed
// requests so a later tick can retry without reusing the same R2 key early.
pub(crate) async fn collect(env: &Env) -> Result<()> {
    let store = Store::new(env)?;
    let db = env.d1("DB")?;
    db.batch(vec![
        db.prepare(cleanup::EXPIRE_REFS),
        db.prepare(cleanup::EXPIRE_RECEIPTS),
    ])
    .await?;
    let mut retry = false;
    for item in rows(&db, cleanup::CLAIM_ABORTS, &[]).await? {
        let key = format!("files/{}", field(&item, "sha256"));
        if store.abort(&key, field(&item, "multipart")).await.is_err() {
            retry = true;
            continue;
        }
        db.prepare(cleanup::FINISH_ABORT)
            .bind(&[
                field(&item, "upload_id").into(),
                field(&item, "lease").into(),
            ])?
            .run()
            .await?;
    }
    for item in rows(&db, cleanup::CLAIM_OBJECTS, &[]).await? {
        let sha = field(&item, "sha256");
        if store.delete(&format!("files/{sha}")).await.is_err() {
            retry = true;
            continue;
        }
        db.prepare(cleanup::FINISH_DELETE)
            .bind(&[sha.into(), field(&item, "lease").into()])?
            .run()
            .await?;
    }
    if retry {
        return Err(worker::Error::RustError("R2 cleanup pending".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pinned_references_can_outlive_the_original_deadline() {
        let mut row = json!({"pinned":0,"expires_at":1234});
        assert_eq!(file_deadline(&row), Some(1234));
        row["pinned"] = json!(1);
        assert_eq!(file_deadline(&row), None);
        row["pinned"] = json!(0);
        row["expires_at"] = Value::Null;
        assert_eq!(file_deadline(&row), Some(0));
    }

    #[test]
    fn only_ordered_complete_parts_match_the_requested_size() {
        let part = |part_number, size| Part {
            part_number,
            size,
            etag: "tag".into(),
        };
        assert!(complete_set(&[part(1, 0)], 0, 8));
        assert!(complete_set(&[part(1, 8), part(2, 1)], 9, 8));
        assert!(complete_set(&[part(1, 8), part(2, 8)], 16, 8));
        assert!(!complete_set(&[], 0, 8));
        assert!(!complete_set(&[part(1, 8)], 9, 8));
        assert!(!complete_set(&[part(2, 1), part(1, 8)], 9, 8));
        assert!(!complete_set(&[part(1, 8), part(1, 1)], 9, 8));
        assert!(!complete_set(&[part(1, 7), part(2, 2)], 9, 8));
        assert!(!complete_set(&[part(1, 8)], 8, 0));
    }

    #[test]
    fn range_math_handles_a_larger_limit_without_requiring_large_buffers() {
        let limits: Value = serde_json::from_str(LIMITS).unwrap();
        let chunk = number(&limits, "chunk_size_bytes");
        let size = 15_u64 << 30;
        let count = size.div_ceil(chunk);
        assert!(count <= number(&limits, "max_parts"));
        let (offset, len) = portion(size, chunk, count).unwrap();
        assert_eq!(offset + len, size);
        assert_eq!(portion(size, chunk, count + 1), None);
        assert_eq!(portion(size, chunk, 0), None);
        assert_eq!(portion(0, chunk, 1), Some((0, 0)));
    }

    #[test]
    fn names_are_single_unicode_components() {
        assert_eq!(leaf(" /tmp/../测试.png "), Some("测试.png"));
        assert_eq!(leaf(r"C:\files\notes.md"), Some("notes.md"));
        for name in [".", "a/..", "path/", "empty\0", "x\ny", &"a".repeat(256)] {
            assert!(leaf(name).is_none());
        }
    }
}
