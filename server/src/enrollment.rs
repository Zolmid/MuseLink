//! Public, owner-approved registration. A signed request proves possession of
//! the device key. It only creates a short-lived proposal, never a membership.
use crate::control::{field, id, now, one};
use crate::digest;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use worker::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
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

fn escaped(name: &str) -> String {
    name.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn bounded(req: &Request, max: usize) -> Result<bool> {
    Ok(req
        .headers()
        .get("Content-Length")?
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|n| (1..=max).contains(&n)))
}

pub async fn handle(req: Request, env: &Env, ip: &str) -> Result<Response> {
    let url = req.url()?;
    let origin = url.origin().ascii_serialization();
    let local = url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && env
            .var("LEGACY_FIXTURES")
            .ok()
            .is_some_and(|v| v.to_string() == "1");
    let public = env.var("PUBLIC_ORIGIN").ok().map(|v| v.to_string());
    if url.query().is_some()
        || !(local && public.is_none()
            || url.scheme() == "https"
                && public.as_deref() == Some(&origin)
                && env.secret("ENROLL_SALT").is_ok()
                && !ip.is_empty())
    {
        return Response::error("Registration unavailable", 404);
    }
    let api = req.path() == "/v1/enroll";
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
        return Response::error("Please retry later", 429);
    }
    let db = env.d1("DB")?;
    let mut out = if api {
        propose(req, &db, &origin).await?
    } else {
        review(req, env, &db, &url, local, ip).await?
    };
    let h = out.headers_mut();
    h.set("Cache-Control", "private, no-store, no-transform")?;
    h.set("Referrer-Policy", "strict-origin")?;
    h.set("X-Content-Type-Options", "nosniff")?;
    h.set("X-Robots-Tag", "noindex, nofollow, noarchive")?;
    h.set("Content-Security-Policy","default-src 'none'; style-src 'unsafe-inline'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'")?;
    Ok(out)
}

async fn propose(mut req: Request, db: &D1Database, origin: &str) -> Result<Response> {
    if req.method() != Method::Post || !bounded(&req, 2048)? {
        return Response::error("Expected a signed enrollment request", 400);
    }
    let raw = req.bytes().await?;
    let auth = req.headers().get("Authorization")?.unwrap_or_default();
    let Some(proof) = auth
        .strip_prefix("MuseLink ")
        .and_then(|p| muselink_auth::verify_post(p, origin, "/v1/enroll", now(), &raw))
    else {
        return Response::error("Invalid enrollment proof", 401);
    };
    let Ok(input) = serde_json::from_slice::<Proposal>(&raw) else {
        return Response::error("Invalid registration", 400);
    };
    if input.owner_authorized == Some(false)
        || !valid_name(&input.person_name)
        || !valid_name(&input.muse_name)
    {
        return Response::error("Invalid registration", 400);
    }
    let hash = digest(proof.public_key);
    let results=db.batch(vec![
        db.prepare("INSERT OR IGNORE INTO enrollment_proofs(key_hash,nonce,expires_at) SELECT ?1,?2,CAST(?3 AS INTEGER) WHERE unixepoch()<=CAST(?3 AS INTEGER)")
            .bind(&[hash.as_str().into(),proof.nonce.into(),proof.expires_at.to_string().into()])?,
        db.prepare("DELETE FROM enrollment_proofs WHERE rowid IN (SELECT rowid FROM enrollment_proofs WHERE expires_at<unixepoch() LIMIT 32)"),
        db.prepare("DELETE FROM enrollments WHERE rowid IN (SELECT rowid FROM enrollments WHERE expires_at<=unixepoch() LIMIT 32)")
    ]).await?;
    if results[0].meta()?.and_then(|m| m.changes) != Some(1) {
        return Response::error("Expired or reused proof", 403);
    }
    let fingerprint = &hash[..16];
    if let Some(found) = one(
        db,
        "SELECT device_id,muse_id,revoked_at FROM devices WHERE token_hash=?",
        &[&hash],
    )
    .await?
    {
        if !found["revoked_at"].is_null() {
            return Response::error("Device revoked", 403);
        }
        return Response::from_json(
            &json!({"op":"enroll","status":"active","fingerprint":fingerprint,
            "muse_id":found["muse_id"],"device_id":found["device_id"]}),
        );
    }
    let rid = Uuid::new_v4().simple().to_string();
    db.prepare("INSERT INTO enrollments(key_hash,request_id,person_name,muse_name,confirmation,expires_at)
        SELECT ?1,?2,?3,?4,?5,unixepoch()+900 WHERE NOT EXISTS(SELECT 1 FROM devices WHERE token_hash=?1)
        ON CONFLICT(key_hash) DO UPDATE SET request_id=excluded.request_id,confirmation=excluded.confirmation,person_name=excluded.person_name,
         muse_name=excluded.muse_name,expires_at=excluded.expires_at WHERE enrollments.expires_at<=unixepoch()")
        .bind(&[hash.as_str().into(),rid.into(),input.person_name.as_str().into(),input.muse_name.as_str().into(),Uuid::new_v4().simple().to_string().into()])?.run().await?;
    let Some(row)=one(db,"SELECT request_id,expires_at FROM enrollments WHERE key_hash=? AND person_name=? AND muse_name=? AND expires_at>unixepoch()",
        &[&hash,&input.person_name,&input.muse_name]).await? else {
        return Response::error("Registration changed, refresh with the original names",409)
    };
    Response::from_json(
        &json!({"op":"enroll","status":"pending","fingerprint":fingerprint,
        "approval_url":format!("{origin}/register/{}",field(&row,"request_id")),"expires_at":row["expires_at"]}),
    )
}

fn page(content: &str) -> Result<Response> {
    Response::from_html(include_str!("register.html").replace("<!--content-->", content))
}

async fn review(
    mut req: Request,
    env: &Env,
    db: &D1Database,
    url: &Url,
    local: bool,
    ip: &str,
) -> Result<Response> {
    let rid = url.path().strip_prefix("/register/").unwrap_or_default();
    if rid.len() != 32
        || !rid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Response::error("Unknown request", 404);
    }
    let Some(row)=one(db,"SELECT person_name,muse_name,key_hash,confirmation FROM enrollments WHERE request_id=? AND expires_at>unixepoch()",&[rid]).await? else {
        return Ok(page("<h1>此链接已失效</h1><p>请让 Muse 重新查询注册状态。</p>")?.with_status(410))
    };
    let key = field(&row, "key_hash");
    let token = field(&row, "confirmation");
    if req.method() == Method::Get {
        return page(&format!(
            r#"<h1>激活 MuseLink</h1>
            <dl><dt>Muse 名称</dt><dd><bdi>{}</bdi></dd><dt>主人显示名</dt><dd><bdi>{}</bdi></dd><dt>设备指纹</dt><dd><code>{}</code></dd></dl>
            <form method="post"><input type="hidden" name="confirmation" value="{}"><label><input type="checkbox" name="confirm" value="yes" required> 我已核对设备并同意激活</label>
            <button type="submit">激活设备</button></form><small>链接有效期为 15 分钟。</small>"#,
            escaped(field(&row, "muse_name")),
            escaped(field(&row, "person_name")),
            &key[..16],
            token
        ));
    }
    if req.method() != Method::Post
        || req.headers().get("Origin")?.as_deref() != Some(&url.origin().ascii_serialization())
        || !bounded(&req, 1024)?
        || !req
            .headers()
            .get("Content-Type")?
            .is_some_and(|s| s.split(';').next() == Some("application/x-www-form-urlencoded"))
    {
        return Response::error("Invalid registration form", 403);
    }
    let form = req.form_data().await?;
    if form.get_field("confirm").as_deref() != Some("yes")
        || form.get_field("confirmation").as_deref() != Some(token)
    {
        return Response::error("Device confirmation required", 403);
    }
    // Quota is consumed only on successful activation. All four inserts and
    // consumption of the one-time proposal commit together or roll back.
    let salt = if local {
        "local-only".to_string()
    } else {
        env.secret("ENROLL_SALT")?.to_string()
    };
    let hour = now() / 3600;
    let bucket = digest(format!("{salt}:{hour}:{ip}"));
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
            return Ok(
                page("<h1>注册过于频繁</h1><p>请在下一个整点后让 Muse 重新发起申请。</p>")?
                    .with_status(429),
            );
        }
        if one(
            db,
            "SELECT 1 AS valid FROM enrollments WHERE request_id=? AND expires_at>unixepoch()",
            &[rid],
        )
        .await?
        .is_none()
        {
            return Response::error("Already processed or expired", 409);
        }
        return Response::error("Please retry later", 503);
    }
    page("<h1>设备已激活</h1><p>返回 Muse 继续接入。</p>")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_are_text_and_fit_the_registration_form() {
        assert_eq!(escaped("A <B> & C"), "A &lt;B&gt; &amp; C");
        assert!(valid_name("测试 Muse"));
        for name in ["", " ", "a\nb", " abc", &"a".repeat(65)] {
            assert!(!valid_name(name));
        }
    }
}
