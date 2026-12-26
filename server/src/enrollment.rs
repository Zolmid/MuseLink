//! Public, owner-approved registration. A signed request proves possession of
//! the device key. It only creates a short-lived proposal, never a membership.
use crate::control::{field, id, now, one};
use crate::{
    digest,
    locale::Locale,
    portal::{self, escape_text},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use worker::*;

// The existing directory requires non-empty owner labels. New devices report only a Muse name.
const NO_OWNER_NAME: &str = "—";

fn unnamed_owner() -> String {
    NO_OWNER_NAME.to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    #[serde(default = "unnamed_owner")]
    person_name: String,
    muse_name: String,
    #[serde(default, deserialize_with = "legacy_flag")]
    owner_authorized: Option<bool>,
}

// An omitted 0.2.0 field is valid. An explicit value must be boolean.
fn legacy_flag<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.trim() == name
        && name.chars().count() <= 64
        && !name.chars().any(char::is_control)
}

fn valid_query(api: bool, query: Option<&str>) -> bool {
    let Some(query) = query else { return true };
    !api && query
        .strip_prefix("lang=")
        .is_some_and(|tag| Locale::parse(tag).is_some_and(|locale| locale.tag() == tag))
}

fn activation_form(
    locale: Locale,
    muse: &str,
    person: &str,
    fingerprint: &str,
    token: &str,
) -> String {
    format!(
        include_str!("register.html"),
        lang = locale.tag(),
        muse_label = locale.pick("Muse", "Muse 名称"),
        owner = if person == NO_OWNER_NAME {
            String::new()
        } else {
            format!(
                "<dt>{}</dt><dd><bdi>{}</bdi></dd>",
                locale.pick("Owner", "主人"),
                escape_text(person)
            )
        },
        fingerprint_label = locale.pick("Device fingerprint", "设备指纹"),
        confirm = locale.pick("I recognize this device", "我已核对设备"),
        activate = locale.pick("Activate device", "激活设备"),
        expires = locale.pick(
            "The link is valid for 15 minutes.",
            "链接有效期为 15 分钟。"
        ),
        muse = escape_text(muse),
        fingerprint = fingerprint,
        token = token,
    )
}

fn bounded(req: &Request, max: usize) -> Result<bool> {
    Ok(req
        .headers()
        .get("Content-Length")?
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|n| (1..=max).contains(&n)))
}

pub async fn handle(req: Request, env: &Env, ip: &str) -> Result<Response> {
    let locale = Locale::from_request(&req);
    let api = req.path() == "/v1/enroll";
    let error = |code, en, zh| {
        let message = locale.pick(en, zh);
        if api {
            api_response(locale, Response::error(message, code)?)
        } else {
            portal::error(locale, req.method() == Method::Post, code, en, zh)
        }
    };
    let url = req.url()?;
    let origin = url.origin().ascii_serialization();
    let local = url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && env
            .var("LEGACY_FIXTURES")
            .ok()
            .is_some_and(|v| v.to_string() == "1");
    let public = env.var("PUBLIC_ORIGIN").ok().map(|v| v.to_string());
    if !valid_query(api, url.query())
        || !(local && public.is_none()
            || url.scheme() == "https"
                && public.as_deref() == Some(&origin)
                && env.secret("ENROLL_SALT").is_ok()
                && !ip.is_empty())
    {
        return error(404, "Registration unavailable", "注册暂不可用");
    }
    let bucket = if api {
        "start"
    } else if req.method() == Method::Post {
        "approve"
    } else {
        "review"
    };
    if !env
        .rate_limiter("ENROLL_LIMITER")?
        .limit(format!("enroll:{bucket}:{ip}"))
        .await?
        .success
    {
        return error(429, "Try again later", "请稍后重试");
    }
    let db = env.d1("DB")?;
    if api {
        api_response(locale, propose(req, &db, &origin, locale).await?)
    } else {
        review(req, env, &db, &url, local, ip, locale).await
    }
}

fn api_response(locale: Locale, mut out: Response) -> Result<Response> {
    let h = out.headers_mut();
    h.set("Content-Language", locale.tag())?;
    h.set("Cache-Control", "private, no-store, no-transform")?;
    h.set("Referrer-Policy", "strict-origin")?;
    h.set("X-Content-Type-Options", "nosniff")?;
    h.set("X-Robots-Tag", "noindex, nofollow, noarchive")?;
    h.set(
        "Content-Security-Policy",
        "default-src 'none'; base-uri 'none'; frame-ancestors 'none'",
    )?;
    Ok(out)
}

const PROPOSE: &str = "
    INSERT INTO enrollments(key_hash,request_id,person_name,muse_name,confirmation,expires_at)
    SELECT ?1,?2,?3,?4,?5,unixepoch()+900 WHERE NOT EXISTS(SELECT 1 FROM devices WHERE token_hash=?1)
    ON CONFLICT(key_hash) DO UPDATE SET request_id=excluded.request_id,confirmation=excluded.confirmation,
        person_name=excluded.person_name,muse_name=excluded.muse_name,expires_at=excluded.expires_at
    WHERE enrollments.expires_at<=unixepoch()";

const STATE: &str = "
    SELECT d.device_id,d.muse_id,d.revoked_at,e.request_id,e.expires_at
    FROM (SELECT ?1 AS key_hash) k
    LEFT JOIN devices d ON d.token_hash=k.key_hash
    LEFT JOIN enrollments e ON e.key_hash=k.key_hash AND e.person_name=?2
        AND e.muse_name=?3 AND e.expires_at>unixepoch()";

async fn propose(
    mut req: Request,
    db: &D1Database,
    origin: &str,
    locale: Locale,
) -> Result<Response> {
    if req.method() != Method::Post || !bounded(&req, 2048)? {
        return Response::error(
            locale.pick("Expected a signed enrollment request", "需要签名的注册请求"),
            400,
        );
    }
    let raw = req.bytes().await?;
    let auth = req.headers().get("Authorization")?.unwrap_or_default();
    let Some(proof) = auth
        .strip_prefix("MuseLink ")
        .and_then(|p| muselink_auth::verify_post(p, origin, "/v1/enroll", now(), &raw))
    else {
        return Response::error(locale.pick("Invalid enrollment proof", "注册签名无效"), 401);
    };
    let Ok(input) = serde_json::from_slice::<Proposal>(&raw) else {
        return Response::error(locale.pick("Invalid registration", "注册信息无效"), 400);
    };
    if input.owner_authorized == Some(false)
        || !valid_name(&input.person_name)
        || !valid_name(&input.muse_name)
    {
        return Response::error(locale.pick("Invalid registration", "注册信息无效"), 400);
    }
    let hash = digest(proof.public_key);
    let results=db.batch(vec![
        db.prepare("INSERT OR IGNORE INTO enrollment_proofs(key_hash,nonce,expires_at) SELECT ?1,?2,CAST(?3 AS INTEGER) WHERE unixepoch()<=CAST(?3 AS INTEGER)")
            .bind(&[hash.as_str().into(),proof.nonce.into(),proof.expires_at.to_string().into()])?,
        db.prepare("DELETE FROM enrollment_proofs WHERE rowid IN (SELECT rowid FROM enrollment_proofs WHERE expires_at<unixepoch() LIMIT 32)"),
        db.prepare("DELETE FROM enrollments WHERE rowid IN (SELECT rowid FROM enrollments WHERE expires_at<=unixepoch() LIMIT 32)")
    ]).await?;
    if results[0].meta()?.and_then(|m| m.changes) != Some(1) {
        return Response::error(
            locale.pick("Expired or reused proof", "签名已过期或已使用"),
            403,
        );
    }
    // Owner activation consumes a proposal and creates the device atomically.
    // Read both states in the proposal batch so a concurrent activation cannot
    // appear to be a registration under a different name.
    let fingerprint = &hash[..16];
    let result = db
        .batch(vec![
            db.prepare(PROPOSE).bind(&[
                hash.as_str().into(),
                Uuid::new_v4().simple().to_string().into(),
                input.person_name.as_str().into(),
                input.muse_name.as_str().into(),
                Uuid::new_v4().simple().to_string().into(),
            ])?,
            db.prepare(STATE).bind(&[
                hash.as_str().into(),
                input.person_name.as_str().into(),
                input.muse_name.as_str().into(),
            ])?,
        ])
        .await?;
    let row = result
        .last()
        .ok_or_else(|| Error::RustError("Missing enrollment batch".into()))?
        .results::<serde_json::Value>()?
        .pop()
        .ok_or_else(|| Error::RustError("Missing enrollment state".into()))?;
    if !row["revoked_at"].is_null() {
        return Response::error(locale.pick("Device revoked", "设备已撤销"), 403);
    }
    if row["device_id"].is_string() {
        return Response::from_json(
            &json!({"op":"enroll","status":"active","fingerprint":fingerprint,
            "muse_id":row["muse_id"],"device_id":row["device_id"]}),
        );
    }
    if !row["request_id"].is_string() {
        return Response::error(
            locale.pick(
                "Retry with the original registration details",
                "请用原注册信息重试",
            ),
            409,
        );
    }
    Response::from_json(
        &json!({"op":"enroll","status":"pending","fingerprint":fingerprint,
        "approval_url":format!("{origin}/register/{}",field(&row,"request_id")),"expires_at":row["expires_at"]}),
    )
}

async fn review(
    mut req: Request,
    env: &Env,
    db: &D1Database,
    url: &Url,
    local: bool,
    ip: &str,
    locale: Locale,
) -> Result<Response> {
    let submitted = req.method() == Method::Post;
    let error = |code, en, zh| portal::error(locale, submitted, code, en, zh);
    let rid = url.path().strip_prefix("/register/").unwrap_or_default();
    if rid.len() != 32
        || !rid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return error(404, "Unknown request", "未找到注册申请");
    }
    let Some(row)=one(db,"SELECT person_name,muse_name,key_hash,confirmation FROM enrollments WHERE request_id=? AND expires_at>unixepoch()",&[rid]).await? else {
        return portal::status(
            locale, 410,
            locale.pick("Link no longer active", "此链接已失效"),
            locale.pick("Ask your Muse to check the registration status.", "请让 Muse 重新查询注册状态。"),
        )
    };
    let key = field(&row, "key_hash");
    let token = field(&row, "confirmation");
    if req.method() == Method::Get {
        let content = activation_form(
            locale,
            field(&row, "muse_name"),
            field(&row, "person_name"),
            &key[..16],
            token,
        );
        return portal::page(
            locale,
            locale.pick("Activate MuseLink", "激活 MuseLink"),
            &content,
        );
    }
    if req.method() != Method::Post
        || req.headers().get("Origin")?.as_deref() != Some(&url.origin().ascii_serialization())
        || !bounded(&req, 1024)?
        || !req
            .headers()
            .get("Content-Type")?
            .is_some_and(|s| s.split(';').next() == Some("application/x-www-form-urlencoded"))
    {
        return error(403, "Invalid registration form", "注册表单无效");
    }
    let form = req.form_data().await?;
    if form.get_field("confirm").as_deref() != Some("yes")
        || form.get_field("confirmation").as_deref() != Some(token)
    {
        return error(403, "Device confirmation required", "需要确认设备");
    }
    // Quota is consumed only on successful activation. All four inserts and
    // consumption of the one-time proposal commit together or roll back.
    let salt = if local {
        "local-only".to_string()
    } else {
        env.secret("ENROLL_SALT")?.to_string()
    };
    let hour = now() / 3600;
    // Multiple isolated test clients share a single loopback address.
    let network = if local { key } else { ip };
    let bucket = digest(format!("{salt}:{hour}:{network}"));
    let person = id("p");
    let muse = id("mu");
    let device = id("dev");
    let batch=vec![
        db.prepare("DELETE FROM enrollment_quota WHERE rowid IN (SELECT rowid FROM enrollment_quota WHERE expires_at<=unixepoch() LIMIT 32)"),
        db.prepare("INSERT INTO enrollment_quota(bucket,accepted,expires_at) VALUES(?,1,?) ON CONFLICT(bucket) DO UPDATE SET accepted=accepted+1")
            .bind(&[bucket.as_str().into(),((hour+1)*3600).to_string().into()])?,
        db.prepare("INSERT INTO people(person_id,person_name)
            VALUES(?1,(SELECT person_name FROM enrollments WHERE request_id=?2 AND confirmation=?3 AND key_hash=?4 AND expires_at>unixepoch()))")
            .bind(&[person.as_str().into(),rid.into(),token.into(),key.into()])?,
        db.prepare("INSERT INTO muses(muse_id,person_id,muse_name) VALUES(?,?,?)")
            .bind(&[muse.as_str().into(),person.into(),field(&row,"muse_name").into()])?,
        db.prepare("INSERT INTO devices(device_id,muse_id,token_hash) VALUES(?,?,?)")
            .bind(&[device.into(),muse.into(),key.into()])?,
        db.prepare("DELETE FROM enrollments WHERE request_id=? AND confirmation=?").bind(&[rid.into(),token.into()])?,
    ];
    if db.batch(batch).await.is_err() {
        if one(
            db,
            "SELECT 1 AS full FROM enrollment_quota WHERE bucket=? AND accepted>=10",
            &[&bucket],
        )
        .await?
        .is_some()
        {
            return Ok(portal::result(
                locale,
                "Hourly limit reached",
                "注册次数已达上限",
                &portal::translated(
                    locale,
                    "Ask your Muse to retry after the next full hour.",
                    "请在下一个整点后让 Muse 重新申请。",
                ),
            )?
            .with_status(429));
        }
        if one(
            db,
            "SELECT 1 AS valid FROM enrollments WHERE request_id=? AND expires_at>unixepoch()",
            &[rid],
        )
        .await?
        .is_none()
        {
            return error(
                409,
                "Already processed or expired",
                "注册申请已处理或已过期",
            );
        }
        return error(503, "Please retry later", "请稍后重试");
    }
    portal::result(
        locale,
        "Device activated",
        "设备已激活",
        &format!(
            "<p>{}</p>",
            portal::translated(
                locale,
                "Return to your Muse to finish setup.",
                "返回 Muse 继续接入。",
            )
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn polling_observes_the_pending_proposal_or_the_activated_device() -> rusqlite::Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(include_str!("../migrations/0001_directory.sql"))?;
        db.execute_batch(include_str!("../migrations/0007_public_enrollment.sql"))?;
        let hash = "a".repeat(64);
        let poll = |name: &str| -> rusqlite::Result<(Option<String>, Option<String>, bool)> {
            let tx = db.unchecked_transaction()?;
            tx.execute(
                PROPOSE,
                [
                    hash.as_str(),
                    &Uuid::new_v4().simple().to_string(),
                    NO_OWNER_NAME,
                    name,
                    &Uuid::new_v4().simple().to_string(),
                ],
            )?;
            let snapshot = tx.query_row(STATE, [hash.as_str(), NO_OWNER_NAME, name], |row| {
                Ok((
                    row.get("request_id")?,
                    row.get("device_id")?,
                    row.get::<_, Option<i64>>("revoked_at")?.is_some(),
                ))
            })?;
            tx.commit()?;
            Ok(snapshot)
        };
        let first = poll("River")?;
        assert!(first.0.is_some() && first.1.is_none());
        assert_eq!(poll("River")?, first);
        assert_eq!(poll("Other")?, (None, None, false));
        db.execute("UPDATE enrollments SET expires_at=unixepoch()-1", [])?;
        let next = poll("River")?;
        assert!(next.0.is_some() && next.0 != first.0);
        db.execute_batch(
            "INSERT INTO people VALUES('p','—');
             INSERT INTO muses VALUES('m','p','River');
             INSERT INTO devices(device_id,muse_id,token_hash)
                SELECT 'd','m',key_hash FROM enrollments;
             DELETE FROM enrollments;",
        )?;
        assert_eq!(poll("River")?, (None, Some("d".into()), false));
        db.execute("UPDATE devices SET revoked_at=unixepoch()", [])?;
        assert_eq!(poll("River")?, (None, Some("d".into()), true));
        assert_eq!(
            db.query_row("SELECT count(*) FROM enrollments", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn muse_reports_its_own_name_without_an_owner_label() {
        let input: Proposal = serde_json::from_str(r#"{"muse_name":"River"}"#).unwrap();
        assert_eq!(input.muse_name, "River");
        assert_eq!(input.person_name, NO_OWNER_NAME);
        for locale in [Locale::En, Locale::Zh] {
            let html = activation_form(
                locale,
                &input.muse_name,
                &input.person_name,
                "abcd",
                "fixed",
            );
            assert!(html.contains("<bdi>River</bdi>"));
            assert!(!html.contains(NO_OWNER_NAME));
            assert!(!html.contains("name=\"muse_name\""));
            assert!(!html.contains("name=\"person_name\""));
        }
        for bad in [r#"{}"#, r#"{"person_name":"Pat"}"#, r#"{"muse_name":null}"#] {
            assert!(serde_json::from_str::<Proposal>(bad).is_err());
        }
    }

    #[test]
    fn names_are_text_and_fit_the_registration_form() {
        assert_eq!(escape_text("A <B> & C"), "A &lt;B&gt; &amp; C");
        assert!(valid_name("测试 Muse"));
        for name in ["", " ", "a\nb", " abc", &"a".repeat(65)] {
            assert!(!valid_name(name));
        }
    }

    #[test]
    fn language_selectors_are_limited_to_browser_pages() {
        for api in [false, true] {
            assert!(valid_query(api, None));
            for q in ["lang=en", "lang=zh-CN"] {
                assert_eq!(valid_query(api, Some(q)), !api);
            }
            for q in [
                "",
                "lang=es",
                "x=1",
                "lang=en&lang=zh-CN",
                "lang=zh-CN&token=x",
            ] {
                assert!(!valid_query(api, Some(q)));
            }
        }
    }

    #[test]
    fn activation_translation_leaves_display_names_and_credentials_intact() {
        for (locale, button) in [(Locale::En, "Activate device"), (Locale::Zh, "激活设备")] {
            let html = activation_form(locale, "M <测试> {lang}", "A & B", "abcd", "fixed");
            assert!(html.contains(button));
            assert!(html.contains("M &lt;测试&gt; {lang}"));
            assert!(html.contains("A &amp; B"));
            assert!(html.contains(r#"name="confirmation" value="fixed""#));
            assert!(html.contains(&format!(r#"action="?lang={}""#, locale.tag())));
        }
    }
}
