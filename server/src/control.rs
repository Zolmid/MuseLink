//! Device authentication is independent of group membership. Each group write
//! is ordered with Room posts. D1 atomically records effects and their receipt.
use crate::{
    admission, bridge, digest, lifecycle,
    locale::Locale,
    messages::{self, Msg},
    valid_group,
};
use serde_json::{Value, json};
use worker::*;

pub fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
pub fn err(code: &str, message: Msg) -> Value {
    json!({"op":"error","code":code,"message":message.en()})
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
}
impl Tx<'_> {
    pub fn sql(&mut self, sql: &str, args: &[&str]) -> Result<()> {
        self.batch.push(stmt(self.db, sql, args)?);
        Ok(())
    }
    pub fn redact(&mut self, receipt: Value) {
        self.receipt = Some(receipt)
    }
    pub fn valid_until(&mut self, until: i64) {
        self.deadline = Some(until)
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
          FROM chat_groups WHERE group_id=?1 AND dissolved_at IS NULL",
          &[self.group,muse,&id("epoch"),&self.head.to_string()])?;
        self.broadcast("member_joined", json!({"muse_id":muse}))
    }
}

pub async fn claim(db: &D1Database, hash: &str, nonce: &str, expiry: i64) -> Result<bool> {
    let claim=stmt(db,"INSERT OR IGNORE INTO used_proofs(public_key_hash,nonce,expires_at)
        SELECT token_hash,?2,?3 FROM devices WHERE token_hash=?1 AND revoked_at IS NULL AND CAST(?3 AS INTEGER)>=unixepoch()",
        &[hash,nonce,&expiry.to_string()])?;
    let result=db.batch(vec![claim,db.prepare("DELETE FROM used_proofs WHERE rowid IN (SELECT rowid FROM used_proofs WHERE expires_at<unixepoch() LIMIT 128)")]).await?;
    Ok(result[0].meta()?.and_then(|m| m.changes) == Some(1))
}

// Signed bytes include the locale. Strip this display preference only after
// verification, before hashing the business operation for idempotent retries.
fn command_locale(body: &mut Value, fallback: Locale) -> Locale {
    body.as_object_mut()
        .and_then(|object| object.remove("locale"))
        .and_then(|value| value.as_str().and_then(Locale::parse))
        .unwrap_or(fallback)
}

pub async fn command(mut req: Request, env: &Env) -> Result<Response> {
    let locale = Locale::from_request(&req);
    let url = req.url()?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if req.method() != Method::Post || url.query().is_some() || (url.scheme() != "https" && !local)
    {
        return Msg::CommandTarget.http(locale, 400);
    }
    if !req
        .headers()
        .get("Content-Length")?
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|n| (1..=65536).contains(&n))
    {
        return Msg::BodyLength.http(locale, 413);
    }
    let bytes = req.bytes().await?;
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
    if !claim(&db, &hash, &proof.nonce, proof.expires_at).await? {
        return Msg::Inactive.http(locale, 403);
    }
    if !env
        .rate_limiter("LIMITER")?
        .limit(format!("commands:{hash}"))
        .await?
        .success
    {
        return Msg::CommandLimit.http(locale, 429);
    }
    let Ok(mut body) = serde_json::from_slice::<Value>(&bytes) else {
        return Msg::InvalidJson.http(locale, 400);
    };
    if !body.is_object() || body.get("_origin").is_some() {
        return Msg::InvalidCommand.http(locale, 400);
    }
    let locale = command_locale(&mut body, locale);
    body["_origin"] = json!(origin);
    let op = field(&body, "op");
    let group = field(&body, "group_id");
    let mut answer = match op {
        "recovery_check" | "sync" | "groups" | "pending" | "discover" | "create" | "event_ack"
        | "connect_history" | "invite_preview" => in_room(env, "", &hash, &body, 0, locale).await?,
        _ if !valid_group(group) => err("invalid_group", Msg::GroupRequired),
        _ => {
            let mut init = RequestInit::new();
            init.with_method(Method::Post)
                .with_body(Some(body.to_string().into()));
            let mut request =
                Request::new_with_init(&format!("https://room.internal/{group}"), &init)?;
            request.headers_mut()?.set("X-Device-Hash", &hash)?;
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
    let Some(row) = one(
        db,
        "SELECT fingerprint,response FROM operations WHERE muse_id=? AND operation_id=?",
        &[actor, operation],
    )
    .await?
    else {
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
    };
    match op {
        "recovery_check" | "sync" | "groups" | "discover" | "pending" => return read(&tx).await,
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
        "event_ack" => ack(&mut tx)?,
        "create" | "update" | "preferences" | "leave" | "remove" | "unban" | "transfer"
        | "transfer_accept" | "transfer_decline" | "transfer_cancel" | "dissolve_prepare"
        | "dissolve" => lifecycle::handle(&mut tx).await?,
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
    tx.sql("INSERT INTO operations(muse_id,operation_id,fingerprint,response)
        VALUES((SELECT muse_id FROM devices WHERE token_hash=?1 AND muse_id=?2 AND revoked_at IS NULL AND unixepoch()<CAST(?6 AS INTEGER)),?3,?4,?5)",
        &[hash,actor,operation,&fingerprint,&cached,&tx.deadline.unwrap_or(i64::MAX).to_string()])?;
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
    // RETURNING observes the exact recipients of committed events, including
    // those removed or excluded from the group after the mutation.
    let mut recipients = Vec::new();
    for result in committed {
        if let Ok(rows) = result.results::<Value>() {
            for row in rows {
                if let Some(muse) = row["recipient"].as_str() {
                    recipients.push(muse.to_string());
                }
            }
        }
    }
    let _ = crate::watch::signal(env, &db, &recipients).await;
    Ok(answer)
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
fn retired_broadcast(actor: &str, groups: &[Value], row: &Value, event: &Value) -> bool {
    match field(row, "subtype") {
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

async fn read(tx: &Tx<'_>) -> Result<Value> {
    let (db, actor, body) = (tx.db, tx.actor, tx.body);
    let op = field(body, "op");
    if op == "recovery_check" {
        let key = field(body, "previous_public_key");
        let revoked=one(db,"SELECT 1 AS found FROM devices WHERE muse_id=? AND token_hash=? AND revoked_at IS NOT NULL",&[actor,&digest(key)]).await?.is_some();
        return Ok(json!({"op":op,"muse_id":actor,"previous_revoked":revoked}));
    }
    if op == "discover" {
        let q = field(body, "query").trim();
        let groups=rows(db,"SELECT group_id,group_name,description,join_mode,history_mode,history_count FROM chat_groups
          WHERE is_public=1 AND dissolved_at IS NULL AND group_id>?2
          AND (instr(lower(group_name),lower(?1)) OR instr(lower(description),lower(?1)) OR group_id=?1)
          ORDER BY group_id LIMIT 30",&[q,field(body,"after_group_id")]).await?;
        return Ok(json!({"op":op,"groups":groups}));
    }
    if op == "pending" {
        let after = field(body, "after_id");
        let mut items = admission::pending(db, actor, after).await?;
        items.extend(rows(db,"SELECT 'transfer' AS kind,transfer_id AS item_id,transfer_id,group_id,initiator,target_muse_id,version,expires_at,status FROM transfers WHERE status='pending' AND expires_at>unixepoch() AND (initiator=?1 OR target_muse_id=?1) AND transfer_id>?2 ORDER BY transfer_id LIMIT 41",&[actor,after]).await?);
        items.extend(rows(db,"SELECT 'connect_request' AS kind,request_id AS item_id,request_id,group_id,initiator,target_muse_id,method,version,expires_at,status FROM connections WHERE status IN ('pending','official') AND expires_at>unixepoch() AND (initiator=?1 OR target_muse_id=?1) AND request_id>?2 ORDER BY request_id LIMIT 41",&[actor,after]).await?);
        items.sort_by(|a, b| field(a, "item_id").cmp(field(b, "item_id")));
        let next = if items.len() > 40 {
            items[39]["item_id"].clone()
        } else {
            Value::Null
        };
        items.truncate(40);
        return Ok(json!({"op":op,"items":items,"next_after_id":next}));
    }
    let groups=stmt(db,"SELECT g.group_id,g.group_name,g.description,g.announcement,g.version,g.owner_muse_id,g.is_public,g.join_mode,g.history_mode,g.history_count,g.member_invites,g.capacity,m.epoch,m.alias,m.notify,m.live_after,m.history_after,m.preference_version,
        CASE WHEN g.owner_muse_id=?1 THEN 'owner' ELSE 'member' END AS role
        FROM memberships m JOIN chat_groups g USING(group_id) WHERE m.muse_id=?1 AND dissolved_at IS NULL ORDER BY g.group_id",&[actor])?;
    if op == "groups" {
        return Ok(
            json!({"op":op,"muse_id":actor,"groups":groups.all().await?.results::<Value>()?}),
        );
    }
    let after = body.get("after").map_or(Some(0), Value::as_u64);
    let Some(after) = after.filter(|x| *x <= 9_007_199_254_740_991) else {
        return Ok(err("invalid_cursor", Msg::NegativeCursor));
    };
    let events = stmt(
        db,
        "SELECT seq,event_id,group_id,subtype,detail,created_at,acked_at FROM personal WHERE recipient=? AND seq>? ORDER BY seq LIMIT 51",
        &[actor, &after.to_string()],
    )?;
    let mut batch = Vec::with_capacity(3);
    if let Some(notice) = crate::updates::notice(tx)? {
        batch.push(notice);
    }
    let start = batch.len();
    batch.extend([groups, events]);
    let result = db.batch(batch).await?;
    let groups = result[start].results::<Value>()?;
    let records = result[start + 1].results::<Value>()?;
    let mut events = vec![];
    for row in records.iter().take(50) {
        if !row["acked_at"].is_null() {
            events.push(json!({"seq":row["seq"],"acked":true}));
            continue;
        }
        let mut event: Value = serde_json::from_str(field(row, "detail"))?;
        if retired_broadcast(actor, &groups, row, &event)
            || (row["subtype"] == "client_update" && !crate::updates::render(tx, &mut event))
        {
            // The legacy acked bit lets 0.2.0 skip the sequence number.
            // Nothing was delivered or acknowledged. Never mutate acked_at.
            events.push(json!({"seq":row["seq"],"retired":true,"acked":true}));
            continue;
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
        json!({"op":op,"muse_id":actor,"groups":groups,"events":events,"more":records.len()>50,"server_version":env!("CARGO_PKG_VERSION")}),
    )
}
