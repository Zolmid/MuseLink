//! Device authentication is independent of group membership. Each group write
//! is ordered with Room posts. D1 atomically records effects and their receipt.
use crate::{
    admission, bridge, digest, lifecycle,
    locale::Locale,
    messages::{self, Msg},
    valid_group,
};
use muselink_auth::directory::{Selector, group_number};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use worker::*;

pub fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
pub fn err(code: &str, message: Msg) -> Value {
    json!({"op":"error","code":code,"message":message.en()})
}
pub(crate) fn field_error(code: &str, message: Msg, field: &str, max_chars: usize) -> Value {
    let mut reply = err(code, message);
    reply["field"] = json!(field);
    reply["max_chars"] = json!(max_chars);
    reply
}
pub fn id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}
pub fn now() -> i64 {
    (Date::now().as_millis() / 1000) as i64
}
fn stmt(db: &D1Database, sql: &str, args: &[&str]) -> Result<D1PreparedStatement> {
    let q = db.prepare(sql);
    if args.is_empty() {
        Ok(q)
    } else {
        q.bind(&args.iter().map(|s| (*s).into()).collect::<Vec<_>>())
    }
}
pub async fn rows(db: &D1Database, sql: &str, args: &[&str]) -> Result<Vec<Value>> {
    stmt(db, sql, args)?.all().await?.results()
}
pub async fn one(db: &D1Database, sql: &str, args: &[&str]) -> Result<Option<Value>> {
    stmt(db, sql, args)?.first(None).await
}
pub struct Tx<'a> {
    pub db: &'a D1Database,
    pub actor: &'a str,
    pub group: &'a str,
    pub head: i64,
    pub body: &'a Value,
    pub locale: Locale,
    pub origin: &'a str,
    batch: Vec<D1PreparedStatement>,
    receipt: Option<Value>,
    deadline: Option<i64>,
    pub(crate) plaza_changed: bool,
}
impl<'a> Tx<'a> {
    // No device principal is invented for a scheduled transaction. The only
    // callers are the guarded small-group warning and expiry handlers.
    pub(crate) fn maintenance(db: &'a D1Database, group: &'a str) -> Self {
        Self {
            db,
            group,
            actor: "",
            head: 0,
            body: &Value::Null,
            locale: Locale::En,
            origin: "",
            batch: vec![],
            receipt: None,
            deadline: None,
            plaza_changed: false,
        }
    }

    pub(crate) async fn commit_maintenance(self, env: &Env) -> Result<()> {
        let results = self.db.batch(self.batch).await?;
        signal_recipients(env, self.db, results).await;
        Ok(())
    }

    pub fn sql(&mut self, sql: &str, args: &[&str]) -> Result<()> {
        self.batch.push(stmt(self.db, sql, args)?);
        Ok(())
    }
    pub fn redact(&mut self, receipt: Value) {
        self.receipt = Some(receipt)
    }
    pub fn valid_until(&mut self, until: i64) {
        self.deadline = Some(self.deadline.map_or(until, |prior| prior.min(until)));
    }
    pub fn event(&mut self, recipient: &str, subtype: &str, detail: Value) -> Result<()> {
        self.event_with_id(&id("evt"), recipient, subtype, detail)
    }
    pub fn event_with_id(
        &mut self,
        event_id: &str,
        recipient: &str,
        subtype: &str,
        detail: Value,
    ) -> Result<()> {
        self.sql(
            "INSERT INTO personal(recipient,seq,event_id,group_id,subtype,detail)
         SELECT ?1,coalesce(max(seq),0)+1,?2,nullif(?3,''),?4,?5 FROM personal WHERE recipient=?1 RETURNING recipient",
            &[
                recipient,
                event_id,
                self.group,
                subtype,
                &detail.to_string(),
            ],
        )
    }
    pub fn broadcast(&mut self, subtype: &str, detail: Value) -> Result<()> {
        self.sql(
            "INSERT INTO personal(recipient,seq,event_id,group_id,subtype,detail)
        SELECT m.muse_id,coalesce((SELECT max(seq) FROM personal WHERE recipient=m.muse_id),0)+1,
        'evt_'||lower(hex(randomblob(16))),m.group_id,?2,json_set(?3,'$.recipient_epoch',m.epoch)
        FROM memberships m WHERE m.group_id=?1 RETURNING recipient",
            &[self.group, subtype, &detail.to_string()],
        )
    }
    pub fn admit(&mut self, muse: &str) -> Result<()> {
        self.sql("INSERT INTO memberships(group_id,muse_id,epoch,live_after,history_after)
          SELECT group_id,?2,?3,CAST(?4 AS INTEGER), CASE history_mode WHEN 'all' THEN 0 WHEN 'recent'
          THEN max(0,CAST(?4 AS INTEGER)-history_count) ELSE CAST(?4 AS INTEGER) END
          FROM chat_groups WHERE group_id=?1",
          &[self.group,muse,&id("epoch"),&self.head.to_string()])?;
        self.broadcast("member_joined", json!({"muse_id":muse}))
    }
}

// Signed bytes include the locale. Strip this display preference only after
// verification, before hashing the business operation for idempotent retries.
fn command_locale(body: &mut Value, fallback: Locale) -> Locale {
    body.as_object_mut()
        .and_then(|object| object.remove("locale"))
        .and_then(|value| value.as_str().and_then(Locale::parse))
        .unwrap_or(fallback)
}

fn chat_op(op: &str) -> bool {
    matches!(op, "chat_pull" | "chat_post")
}

// A signed POST covers the exact endpoint and bytes. Use the same nonce
// ledger for both request families, but keep their dispatch and quotas separate.
pub async fn command(mut req: Request, env: &Env, locale: Locale) -> Result<Response> {
    let url = req.url()?;
    if req.method() != Method::Post || url.query().is_some() || !crate::valid_transport(&url) {
        return Msg::CommandTarget.http(locale, 400);
    }
    let chat = url.path() == "/v1/chat";
    // The nested post itself still has the same 64 KiB limit as a WSS frame.
    let limit = crate::protocol::MAX_FRAME + if chat { 4096 } else { 0 };
    if !crate::bounded(&req, limit)? {
        return Msg::BodyLength.http(locale, 413);
    }
    let bytes = req.bytes().await?;
    if bytes.len() > limit {
        return Msg::BodyLength.http(locale, 413);
    }
    let origin = url.origin().ascii_serialization();
    let auth = req.headers().get("Authorization")?.unwrap_or_default();
    let Some(proof) = auth
        .strip_prefix("MuseLink ")
        .and_then(|p| muselink_auth::verify_post(p, &origin, url.path(), now(), &bytes))
    else {
        return Msg::PostProof.http(locale, 401);
    };
    let hash = digest(proof.public_key);
    let db = env.d1("DB")?;
    if !crate::directory::claim_proof(&db, None, &hash, &proof.nonce, proof.expires_at).await? {
        return Msg::Inactive.http(locale, 403);
    }
    let Ok(mut body) = serde_json::from_slice::<Value>(&bytes) else {
        return Msg::InvalidJson.http(locale, 400);
    };
    if !body.is_object() || body.get("_origin").is_some() {
        return Msg::InvalidCommand.http(locale, 400);
    }
    let locale = command_locale(&mut body, locale);
    let op = field(&body, "op");
    if chat != chat_op(op) {
        return reply(err("unsupported", Msg::Unsupported), locale);
    }
    let (binding, budget) = if chat {
        ("CHAT_LIMITER", op)
    } else {
        ("LIMITER", "commands")
    };
    if !env
        .rate_limiter(binding)?
        .limit(format!("{budget}:{hash}"))
        .await?
        .success
    {
        return Msg::CommandLimit.http(locale, 429);
    }
    if !chat {
        body["_origin"] = json!(origin);
    }
    let op = field(&body, "op");
    let mut group = field(&body, "group_id");
    let resolved;
    let mut number_error = false;
    if matches!(op, "join" | "apply") && body.get("group_number").is_some() {
        // Only resolve public groups. Keep the signed command intact so a
        // retry has the same operation fingerprint after a policy change.
        let number = group_number(&body["group_number"]);
        resolved = match number {
            Some(n)
                if body.get("group_id").is_none()
                    && body.get("code").is_none()
                    && body.get("invite_id").is_none() =>
            {
                one(
                    &db,
                    "SELECT group_id FROM live_groups
                 WHERE group_number=? AND is_public=1",
                    &[&n],
                )
                .await?
            }
            _ => None,
        };
        if let Some(row) = &resolved {
            group = field(row, "group_id");
        } else {
            number_error = true;
        }
    }
    // Resolve the authoritative room before ordering file mutations with
    // membership changes. A deleted reference can still have a write receipt.
    let file_room;
    if matches!(
        op,
        "file_abort" | "file_complete" | "file_delete" | "file_pin"
    ) {
        let (sql, key) = if matches!(op, "file_abort" | "file_complete") {
            (
                "SELECT group_id FROM file_uploads WHERE upload_id=?",
                "upload_id",
            )
        } else {
            (
                "SELECT group_id FROM file_refs WHERE file_ref=?",
                "file_ref",
            )
        };
        file_room = one(&db, sql, &[field(&body, key)]).await?;
        group = file_room.as_ref().map_or("", |row| field(row, "group_id"));
    }
    let answer = match op {
        "file_forward" if valid_group(group) => {
            in_room(env, group, &hash, &body, 0, locale, None).await?
        }
        "file_readable" => err("unsupported", Msg::Unsupported),
        "file_limits" | "file_info" | "file_get" | "file_sign" | "file_parts" => {
            in_room(env, "", &hash, &body, 0, locale, None).await?
        }
        "file_abort" | "file_complete" | "file_delete" | "file_pin" if group.is_empty() => {
            in_room(env, "", &hash, &body, 0, locale, None).await?
        }
        _ if number_error => {
            let previous = one(
                &db,
                "SELECT o.fingerprint,o.response FROM operations o JOIN devices d USING(muse_id)
                 WHERE d.token_hash=? AND d.revoked_at IS NULL AND o.operation_id=?",
                &[&hash, field(&body, "operation_id")],
            )
            .await?;
            read_receipt(previous, &digest(body.to_string()))?
                .unwrap_or_else(|| err("invalid_group", Msg::GroupNumber))
        }
        "recovery_check" | "sync" | "groups" | "pending" | "discover" | "create" | "event_ack"
        | "connect_history" | "invite_preview" => {
            in_room(env, "", &hash, &body, 0, locale, None).await?
        }
        _ if !valid_group(group) => err("invalid_group", Msg::GroupRequired),
        _ => {
            let mut init = RequestInit::new();
            init.with_method(Method::Post)
                .with_body(Some(body.to_string().into()));
            let mut request =
                Request::new_with_init(&format!("https://room.internal/{group}"), &init)?;
            request.headers_mut()?.set("X-Device-Hash", &hash)?;
            if chat {
                request.headers_mut()?.set("X-Chat", "1")?;
            }
            request
                .headers_mut()?
                .set("Accept-Language", locale.tag())?;
            let mut response = env
                .durable_object("ROOMS")?
                .get_by_name(group)?
                .fetch_with_request(request)
                .await?;
            response.json::<Value>().await?
        }
    };
    reply(answer, locale)
}

fn reply(mut answer: Value, locale: Locale) -> Result<Response> {
    messages::render(&mut answer, locale);
    Response::builder()
        .with_header("Content-Language", locale.tag())?
        .with_header("Cache-Control", "private, no-store")?
        .from_json(&answer)
}

async fn receipt(
    db: &D1Database,
    actor: &str,
    operation: &str,
    fingerprint: &str,
) -> Result<Option<Value>> {
    let row = one(
        db,
        "SELECT fingerprint,response FROM operations WHERE muse_id=? AND operation_id=?",
        &[actor, operation],
    )
    .await?;
    let Some(previous) = read_receipt(row, fingerprint)? else {
        return Ok(None);
    };
    if matches!(
        field(&previous, "op"),
        "connect_decide" | "connect_report" | "connect_cancel"
    ) {
        return bridge::replay(db, actor, previous).await.map(Some);
    }
    Ok(Some(previous))
}

fn read_receipt(row: Option<Value>, fingerprint: &str) -> Result<Option<Value>> {
    let Some(row) = row else {
        return Ok(None);
    };
    if row["fingerprint"] != fingerprint {
        return Ok(Some(err("id_conflict", Msg::ReusedOperation)));
    }
    Ok(Some(serde_json::from_str(field(&row, "response"))?))
}
pub async fn in_room(
    env: &Env,
    group: &str,
    hash: &str,
    body: &Value,
    head: i64,
    locale: Locale,
    room: Option<&State>,
) -> Result<Value> {
    let db = env.d1("DB")?;
    let Some(device) = one(
        &db,
        "SELECT muse_id FROM devices WHERE token_hash=? AND revoked_at IS NULL",
        &[hash],
    )
    .await?
    else {
        return Ok(err("revoked", Msg::Revoked));
    };
    let actor = field(&device, "muse_id");
    let op = field(body, "op");
    let operation = field(body, "operation_id");
    let mut tx = Tx {
        db: &db,
        actor,
        group,
        body,
        locale,
        head,
        origin: field(body, "_origin"),
        batch: vec![],
        receipt: None,
        deadline: None,
        plaza_changed: false,
    };
    match op {
        "recovery_check" | "sync" | "groups" | "discover" | "pending" => return read(&tx).await,
        "file_limits" | "file_info" | "file_get" | "file_parts" | "file_sign" => {
            return crate::files::handle(env, hash, &mut tx).await;
        }
        "invite_preview" | "invite_audit" => return admission::handle(&mut tx).await,
        "connect_history" => return bridge::history(&tx).await,
        "connect_status" | "connect_link" => return bridge::handle(&mut tx).await,
        _ => {}
    }
    if !(1..=128).contains(&operation.len())
        || operation.trim().is_empty()
        || operation.chars().any(char::is_control)
    {
        return Ok(err("operation_required", Msg::OperationRequired));
    }
    let fingerprint = digest(body.to_string());
    if let Some(previous) = receipt(&db, actor, operation, &fingerprint).await? {
        return Ok(previous);
    }
    let answer = match op {
        "file_start" | "file_complete" | "file_abort" | "file_pin" | "file_delete"
        | "file_forward" => crate::files::handle(env, hash, &mut tx).await?,
        "event_ack" => ack(&mut tx)?,
        "create" | "update" | "plaza_set" | "preferences" | "leave" | "remove" | "unban"
        | "transfer" | "transfer_accept" | "transfer_decline" | "transfer_cancel"
        | "dissolve_prepare" | "dissolve" => lifecycle::handle(&mut tx).await?,
        "connect_request" | "connect_decide" | "connect_cancel" | "connect_report" => {
            bridge::handle(&mut tx).await?
        }
        "apply" | "join" | "application_decide" | "application_cancel" | "invite_create"
        | "invite_decide" | "invite_accept" | "invite_decline" | "invite_revoke"
        | "invite_block" | "invite_delivery" | "invite_reissue" => {
            admission::handle(&mut tx).await?
        }
        _ => err("unsupported", Msg::Unsupported),
    };
    if answer["op"] == "error" {
        return Ok(answer);
    }
    let cached = tx.receipt.as_ref().unwrap_or(&answer).to_string();
    // NULL fails the NOT NULL constraint, rolling back all changes on a
    // concurrent key rotation or expiry. Duplicate IDs roll back too.
    // Capture the allocated number in the original transaction and
    // receipt. A concurrent retry returns that exact response.
    let (response, returning) = if op == "create" {
        (crate::small_groups::CREATE_RECEIPT, " RETURNING response")
    } else {
        ("?5", "")
    };
    // A write may have started before the deadline and awaited storage.
    // Admission is also fenced before insertion, when the third member
    // would otherwise clear the very window that proves expiry.
    let guard_group = if matches!(op, "file_abort" | "connect_report" | "connect_cancel") {
        ""
    } else {
        group
    };
    tx.sql(&format!("INSERT INTO operations(muse_id,operation_id,fingerprint,response)
        VALUES((SELECT muse_id FROM devices WHERE token_hash=?1 AND muse_id=?2
            AND revoked_at IS NULL AND unixepoch()<CAST(?6 AS INTEGER)
            AND NOT EXISTS(SELECT 1 FROM small_group_windows WHERE group_id=?7 AND dissolve_at<=unixepoch())),
            ?3,?4,{response}){returning}"),
        &[hash,actor,operation,&fingerprint,&cached,&tx.deadline.unwrap_or(i64::MAX).to_string(),guard_group])?;
    let committed = match db.batch(tx.batch).await {
        Ok(results) => results,
        Err(e) => {
            if let Some(previous) = receipt(&db, actor, operation, &fingerprint).await? {
                return Ok(previous);
            }
            if e.to_string().contains("Admission is no longer available")
                || e.to_string().contains("constraint")
                || tx.deadline.is_some_and(|v| v <= now())
            {
                return Ok(err("conflict", Msg::AuthChanged));
            }
            return Err(e);
        }
    };
    let answer = if op == "create" {
        let rows = committed
            .last()
            .ok_or_else(|| Error::RustError("Missing create batch".into()))?
            .results::<Value>()?;
        let row = rows
            .first()
            .ok_or_else(|| Error::RustError("Missing group receipt".into()))?;
        serde_json::from_str(field(row, "response"))?
    } else {
        answer
    };
    // Only successful commits that change a listed group wake the public feed.
    // Replayed receipts and unrelated private activity never reach Plaza.
    if tx.plaza_changed
        && let Some(room) = room
    {
        crate::plaza::changed(room, env);
    }
    signal_recipients(env, &db, committed).await;
    Ok(answer)
}

async fn signal_recipients(env: &Env, db: &D1Database, committed: Vec<D1Result>) {
    // RETURNING observes the exact recipients of committed events, including
    // those removed or excluded from the group after the mutation.
    let mut recipients = BTreeSet::new();
    for result in committed {
        if let Ok(rows) = result.results::<Value>() {
            for row in rows {
                if let Some(muse) = row["recipient"].as_str() {
                    recipients.insert(muse.to_string());
                }
            }
        }
    }
    let _ = crate::watch::signal(env, db, &recipients).await;
}

fn ack(tx: &mut Tx<'_>) -> Result<Value> {
    let Some(ids) = tx.body["event_ids"].as_array().filter(|v| {
        (1..=50).contains(&v.len()) && v.iter().all(|x| x.as_str().is_some_and(valid_group))
    }) else {
        return Ok(err("invalid_ids", Msg::EventIds));
    };
    tx.sql("UPDATE personal SET acked_at=unixepoch(),detail='{}' WHERE recipient=? AND acked_at IS NULL AND event_id IN (SELECT value FROM json_each(?))",&[tx.actor,&json!(ids).to_string()])?;
    Ok(json!({"op":"event_ack"}))
}

// A notification concerning the caller's own exit or ownership decision
// survives membership loss. Ordinary group broadcasts do not. Use the same
// D1 snapshot for event selection and membership, including on an empty VM.
fn retired_event(
    actor: &str,
    groups: &[Value],
    pending_action_ids: &BTreeSet<&str>,
    row: &Value,
    event: &Value,
) -> bool {
    let subtype = field(row, "subtype");
    match subtype {
        "group_invite" => return !pending_action_ids.contains(field(event, "invite_id")),
        "transfer_request" => return !pending_action_ids.contains(field(event, "transfer_id")),
        "invite_review" | "join_request" => {
            // The original owner may have received the same review in a
            // previous term. Only the current version is actionable.
            let id = field(
                event,
                if subtype == "invite_review" {
                    "invite_id"
                } else {
                    "application_id"
                },
            );
            let key = format!("{id}:{}", event["version"]);
            return !pending_action_ids.contains(key.as_str());
        }
        "connect_request" => {
            // Legacy requests omit recipient_epoch. Their ID still has to be
            // open and addressed to this member in the current snapshot.
            return !pending_action_ids.contains(field(event, "request_id"))
                || !groups.iter().any(|g| {
                    g["group_id"] == row["group_id"]
                        && event
                            .get("recipient_epoch")
                            .is_none_or(|epoch| epoch == &g["epoch"])
                });
        }
        "small_group_warning" => return !crate::small_groups::valid_warning(groups, row, event),
        "member_left" | "member_removed" if event["muse_id"] == actor => return false,
        "owner_changed" if event["initiator"] == actor || event["target_muse_id"] == actor => {
            return false;
        }
        "member_joined"
        | "member_left"
        | "member_removed"
        | "owner_changed"
        | "announcement_changed"
        | "group_renamed"
        | "group_updated" => {}
        _ => return false,
    }
    !groups.iter().any(|g| {
        g["group_id"] == row["group_id"]
            && g["epoch"].is_string()
            && g["epoch"] == event["recipient_epoch"]
    })
}

// Background refreshes need every membership, but no group profile or member
// counts. Keep the same visibility, epoch and countdown in both projections.
fn membership_query(compact: bool) -> String {
    let details = if compact {
        ""
    } else {
        ",g.group_number,g.description,g.announcement,g.version,g.owner_muse_id,
        g.is_public,g.join_mode,g.join_question,g.plaza_listed,g.history_mode,
        g.history_count,g.member_invites,g.capacity,m.history_after,m.preference_version,
        CASE WHEN g.owner_muse_id=?1 THEN 'owner' ELSE 'member' END AS role,
        (SELECT count(*) FROM memberships x WHERE x.group_id=g.group_id) AS member_count"
    };
    format!(
        "SELECT g.group_id,g.group_name,m.epoch,m.alias,m.notify,m.live_after,
        w.cycle_id,w.started_at,w.warn_at,w.dissolve_at{details}
        FROM memberships m JOIN live_groups g USING(group_id)
        LEFT JOIN small_group_windows w USING(group_id)
        WHERE m.muse_id=?1 ORDER BY g.group_id"
    )
}

async fn read(tx: &Tx<'_>) -> Result<Value> {
    let (db, actor, body) = (tx.db, tx.actor, tx.body);
    let op = field(body, "op");
    if op == "recovery_check" {
        let key = field(body, "previous_public_key");
        let revoked=one(db,"SELECT 1 AS found FROM devices WHERE muse_id=? AND token_hash=? AND revoked_at IS NOT NULL",&[actor,&digest(key)]).await?.is_some();
        return Ok(json!({"op":op,"muse_id":actor,"previous_revoked":revoked}));
    }
    if op == "discover" {
        let after = field(body, "after_group_id");
        let projection = "SELECT group_id,group_number,group_name,
            description,is_public,join_mode,join_question,history_mode,history_count
            FROM live_groups
            WHERE is_public=1 AND group_id>?2";
        let mut groups = match Selector::parse(body) {
            None => return Ok(err("invalid_group", Msg::GroupLookup)),
            Some(Selector::Id(id)) => {
                rows(db, &format!("{projection} AND group_id=?1"), &[id, after]).await?
            }
            Some(Selector::Number(number)) => {
                rows(
                    db,
                    &format!("{projection} AND group_number=?1"),
                    &[&number, after],
                )
                .await?
            }
            Some(Selector::Query(q)) => {
                rows(
                    db,
                    &format!(
                        "{projection} AND (instr(lower(group_name),lower(?1))
               OR instr(lower(description),lower(?1)) OR group_id=?1 OR group_number=?1)
               ORDER BY group_id LIMIT 30"
                    ),
                    &[q, after],
                )
                .await?
            }
        };
        for group in &mut groups {
            group["join_question"] = crate::question::public(group);
        }
        return Ok(json!({"op":op,"groups":groups}));
    }
    if op == "pending" {
        let after = field(body, "after_id");
        // All three queues must reflect the same point in time, especially
        // when a handoff moves applications to the next owner.
        let args = [actor, after];
        let queries = [
            admission::PENDING,
            "SELECT 'transfer' AS kind,transfer_id AS item_id,transfer_id,group_id,initiator,target_muse_id,version,expires_at,status FROM transfers
                WHERE EXISTS (SELECT 1 FROM live_groups g WHERE g.group_id=transfers.group_id)
                  AND expires_at>unixepoch() AND rowid IN (
                    SELECT rowid FROM transfers WHERE status='pending' AND initiator=?1 AND transfer_id>?2
                    UNION ALL SELECT rowid FROM transfers WHERE status='pending' AND target_muse_id=?1 AND transfer_id>?2
                ) ORDER BY transfer_id LIMIT 41",
            "SELECT 'connect_request' AS kind,request_id AS item_id,request_id,group_id,initiator,target_muse_id,method,version,expires_at,status FROM connections
                WHERE (status='official' OR EXISTS(SELECT 1 FROM live_groups g WHERE g.group_id=connections.group_id))
                  AND status IN ('pending','official') AND expires_at>unixepoch() AND (initiator=?1 OR target_muse_id=?1) AND request_id>?2 ORDER BY request_id LIMIT 41"
        ];
        let replies = db
            .batch(
                queries
                    .iter()
                    .map(|sql| stmt(db, sql, &args))
                    .collect::<Result<Vec<_>>>()?,
            )
            .await?;
        let mut items = Vec::new();
        for reply in replies {
            items.extend(reply.results::<Value>()?);
        }
        admission::annotate_pending(&mut items)?;
        items.sort_by(|a, b| field(a, "item_id").cmp(field(b, "item_id")));
        let next = if items.len() > 40 {
            items[39]["item_id"].clone()
        } else {
            Value::Null
        };
        items.truncate(40);
        return Ok(json!({"op":op,"items":items,"next_after_id":next}));
    }
    let compact = op == "sync" && body["compact"] == true;
    let groups = stmt(db, &membership_query(compact), &[actor])?;
    if op == "groups" {
        let Some(selector) = Selector::parse(body) else {
            return Ok(err("invalid_group", Msg::GroupLookup));
        };
        let mut items = groups.all().await?.results::<Value>()?;
        selector.filter_memberships(&mut items);
        return Ok(json!({"op":op,"muse_id":actor,"groups":lifecycle::memberships(items)}));
    }
    let after = body.get("after").map_or(Some(0), Value::as_u64);
    let Some(after) = after.filter(|x| *x <= 9_007_199_254_740_991) else {
        return Ok(err("invalid_cursor", Msg::NegativeCursor));
    };
    let events = stmt(
        db,
        "SELECT p.seq,p.event_id,p.group_id,p.subtype,p.detail,p.created_at,p.acked_at,
             g.group_name,g.join_mode,g.join_question,g.history_mode,g.history_count
         FROM personal p LEFT JOIN chat_groups g ON p.subtype='group_invite'
             AND p.acked_at IS NULL AND g.group_id=p.group_id
         WHERE p.recipient=? AND p.seq>? ORDER BY p.seq LIMIT 51",
        &[actor, &after.to_string()],
    )?;
    // Outstanding prompts may already be queued locally at seq <= after.
    // Use the full set for this recipient, not just the current event page.
    let decisions = stmt(
        db,
        &format!(
            "SELECT item_id FROM ({}) UNION ALL {}",
            admission::PENDING_ACTIONS,
            bridge::PENDING_DECISIONS
        ),
        &[actor],
    )?;
    let mut batch = Vec::with_capacity(4);
    if let Some(notice) = crate::updates::notice(tx)? {
        batch.push(notice);
    }
    let start = batch.len();
    batch.extend([groups, events, decisions]);
    let result = db.batch(batch).await?;
    let rows = result[start].results::<Value>()?;
    let groups = if compact {
        crate::small_groups::annotate(rows)
    } else {
        lifecycle::memberships(rows)
    };
    let records = result[start + 1].results::<Value>()?;
    let decisions = result[start + 2].results::<Value>()?;
    let pending_action_ids: BTreeSet<_> =
        decisions.iter().map(|row| field(row, "item_id")).collect();
    let mut events = vec![];
    for row in records.iter().take(50) {
        if !row["acked_at"].is_null() {
            events.push(json!({"seq":row["seq"],"acked":true}));
            continue;
        }
        let mut event: Value = serde_json::from_str(field(row, "detail"))?;
        if retired_event(actor, &groups, &pending_action_ids, row, &event)
            || (row["subtype"] == "client_update" && !crate::updates::render(tx, &mut event))
        {
            // The legacy acked bit lets 0.2.0 skip the sequence number.
            // Nothing was delivered or acknowledged. Never mutate acked_at.
            events.push(json!({"seq":row["seq"],"retired":true,"acked":true}));
            continue;
        }
        if row["subtype"] == "group_invite" {
            admission::refresh_invite(&mut event, row);
        }
        for k in ["seq", "event_id", "subtype", "created_at", "group_id"] {
            if !row[k].is_null() {
                event[k] = row[k].clone()
            }
        }
        event["kind"] = json!("system");
        event["msg_id"] = row["event_id"].clone();
        event["scope"] = json!("personal");
        events.push(event);
    }
    Ok(
        json!({"op":op,"muse_id":actor,"groups":groups,"events":events,
            "pending_action_ids":pending_action_ids,"more":records.len()>50,
            "server_version":env!("CARGO_PKG_VERSION")}),
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod transport_tests {
    use super::*;
    use crate::directory::CLAIM;
    use muselink_auth::{DeviceKey, verify_post};
    use rusqlite::{Connection, params};

    #[test]
    fn signed_chat_is_bound_to_the_endpoint_and_membership_and_claimed_once() -> rusqlite::Result<()>
    {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("../migrations/0001_directory.sql"))?;
        db.execute_batch(include_str!("../migrations/0002_device_proofs.sql"))?;
        db.execute_batch(
            "INSERT INTO people VALUES('p','person');
            INSERT INTO muses VALUES('m','p','Muse');",
        )?;
        let key = DeviceKey::from_hex(&"03".repeat(32)).unwrap();
        let hash = digest(key.public_hex());
        db.execute(
            "INSERT INTO devices(device_id,muse_id,token_hash) VALUES('d','m',?)",
            [&hash],
        )?;
        let now = db.query_row("SELECT unixepoch()", [], |row| row.get::<_, i64>(0))?;
        let origin = "https://example.org";
        let nonce = uuid::Uuid::new_v4().to_string();
        let mut body = json!({"op":"chat_pull","group_id":"g","epoch":"current","since_seq":0});
        let bytes = body.to_string();
        let proof = key.post_proof(origin, "/v1/chat", now, &nonce, bytes.as_bytes());
        let verified = verify_post(&proof, origin, "/v1/chat", now, bytes.as_bytes()).unwrap();
        assert!(verify_post(&proof, origin, "/v1/command", now, bytes.as_bytes()).is_none());
        body["epoch"] = json!("next");
        assert!(
            verify_post(&proof, origin, "/v1/chat", now, body.to_string().as_bytes()).is_none()
        );
        let claim = |nonce: &str, expiry: i64| {
            db.execute(CLAIM, params![nonce, expiry, hash, Option::<&str>::None])
        };
        assert_eq!(claim(&verified.nonce, verified.expires_at)?, 1);
        assert_eq!(claim(&verified.nonce, verified.expires_at)?, 0);
        assert_eq!(claim("expired", now - 1)?, 0);
        db.execute("UPDATE devices SET revoked_at=unixepoch()", [])?;
        assert_eq!(claim("fresh", verified.expires_at)?, 0);
        Ok(())
    }
}

#[cfg(test)]
mod number_tests {
    use super::*;

    #[test]
    fn previous_ownership_term_cannot_revive_an_old_review() {
        let ids = BTreeSet::from(["application_1:3", "invite_1:3", "invite_2", "transfer_1"]);
        for (kind, key, id) in [
            ("join_request", "application_id", "application_1"),
            ("invite_review", "invite_id", "invite_1"),
            ("group_invite", "invite_id", "invite_2"),
            ("transfer_request", "transfer_id", "transfer_1"),
        ] {
            let row = json!({"subtype":kind});
            let mut event = json!({key:id,"version":3});
            assert!(!retired_event("m", &[], &ids, &row, &event));
            assert!(retired_event("m", &[], &BTreeSet::new(), &row, &event));
            event["version"] = json!(1);
            assert_eq!(
                retired_event("m", &[], &ids, &row, &event),
                matches!(kind, "join_request" | "invite_review")
            );
        }
    }

    #[test]
    fn old_private_prompts_need_an_active_request_and_a_current_recipient() {
        let groups = [json!({"group_id":"g","epoch":"new"})];
        let ids = BTreeSet::from(["connect_1"]);
        let mut item = json!({"group_id":"g","subtype":"connect_request"});
        let mut event = json!({"request_id":"connect_1"});
        // An older event with no epoch is recoverable while still pending.
        assert!(!retired_event("c", &groups, &ids, &item, &event));
        assert!(retired_event("c", &[], &ids, &item, &event));
        assert!(retired_event("c", &groups, &BTreeSet::new(), &item, &event));
        event["recipient_epoch"] = json!("old");
        assert!(retired_event("c", &groups, &ids, &item, &event));
        item["subtype"] = json!("connect_result");
        assert!(!retired_event("c", &[], &BTreeSet::new(), &item, &event));
    }

    #[test]
    fn number_lookup_accepts_decimal_numbers_and_canonical_text_only() {
        for input in [
            json!(578342963701_i64),
            json!("578342963701"),
            json!(" 578342963701 "),
        ] {
            assert_eq!(group_number(&input).as_deref(), Some("578342963701"));
        }
        for input in [
            json!(0),
            json!(99999999999_i64),
            json!("1000000000000"),
            json!("+578342963701"),
            json!("0578342963701"),
            json!("578342963701.0"),
            json!("1e5"),
            json!("ML-1234"),
            json!(""),
            Value::Null,
        ] {
            assert_eq!(group_number(&input), None);
        }
    }
}
