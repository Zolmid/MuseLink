//! Invite-only operator console. The browser never stores a session or a device secret.
//! Protect /admin at the Cloudflare edge as well as requiring the Worker secret.
use crate::{
    digest,
    locale::Locale,
    portal::{self, escape_text, translated},
    valid_group,
};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use uuid::Uuid;
use worker::{D1Database, Env, Method, Request, Response, Result};

fn form(locale: Locale, form_id: &str) -> String {
    format!(
        include_str!("admin.html"),
        lang = locale.tag(),
        form_id = form_id,
        action = locale.pick("Action", "操作"),
        list = locale.pick("List members and devices", "查看成员和设备"),
        issue = locale.pick(
            "Replace key and revoke all old devices",
            "换发密钥并撤销所有旧设备"
        ),
        revoke = locale.pick("Revoke one device", "撤销指定设备"),
        admin_key = locale.pick("Admin key", "管理密钥"),
        muse_id = locale.pick("Existing Muse ID", "已有 Muse ID"),
        device_id = locale.pick("Device ID", "设备 ID"),
        rotate = locale.pick("For key replacement", "换发密钥时填写"),
        remove = locale.pick("For device revocation", "撤销设备时填写"),
        submit = locale.pick("Run action", "执行操作"),
    )
}

async fn page(locale: Locale, db: &D1Database) -> Result<Response> {
    let form_id = Uuid::new_v4().to_string();
    db.batch(vec![
        db.prepare("DELETE FROM admin_forms WHERE rowid IN (SELECT rowid FROM admin_forms WHERE expires_at < unixepoch() LIMIT 64)"),
        db.prepare("INSERT INTO admin_forms VALUES(?,unixepoch()+600)").bind(&[form_id.as_str().into()])?,
    ]).await?;
    portal::page(
        locale,
        locale.pick("Members and devices", "成员与设备管理"),
        &form(locale, &form_id),
    )
}

fn result(locale: Locale, en: &str, zh: &str, content: &str) -> Result<Response> {
    let back = format!(
        r#"<div class="back"><a class="cta original" href="/admin?lang={}" lang="{}">{}</a><a class="cta alternate" href="/admin?lang={}" lang="{}">{}</a></div>"#,
        locale.tag(),
        locale.tag(),
        locale.pick("Back to admin", "返回管理页"),
        locale.pick("zh-CN", "en"),
        locale.pick("zh-CN", "en"),
        locale.pick("返回管理页", "Back to admin"),
    );
    portal::result(locale, en, zh, &format!("{content}{back}"))
}

#[derive(Deserialize)]
struct Row {
    person_name: String,
    muse_name: String,
    muse_id: String,
    group_id: Option<String>,
    device_id: Option<String>,
}

async fn list(locale: Locale, db: &D1Database) -> Result<Response> {
    let rows = db
        .prepare(
            "SELECT p.person_name,m.muse_name,m.muse_id,g.group_id,d.device_id
         FROM muses m JOIN people p USING(person_id)
         LEFT JOIN memberships g USING(muse_id)
         LEFT JOIN devices d ON m.muse_id=d.muse_id AND d.revoked_at IS NULL
         ORDER BY p.person_name,m.muse_id,g.group_id LIMIT 201",
        )
        .all()
        .await?
        .results::<Row>()?;
    let mut html = format!(
        r#"<section><div class="scroll" role="region" aria-labelledby="page-title" tabindex="0"><table><thead><tr><th>{}</th><th>{}</th><th>Muse ID</th><th>{}</th></tr></thead><tbody>"#,
        translated(locale, "Owner / Muse", "主人 / Muse"),
        translated(locale, "Group ID", "群 ID"),
        translated(locale, "Device ID", "设备 ID"),
    );
    for row in rows.iter().take(200) {
        html.push_str(&format!(
            "<tr><td><bdi>{}</bdi> / <bdi>{}</bdi></td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_text(&row.person_name),
            escape_text(&row.muse_name),
            row.group_id
                .as_deref()
                .map(escape_text)
                .unwrap_or_else(|| translated(locale, "No group", "未入群")),
            escape_text(&row.muse_id),
            row.device_id
                .as_deref()
                .map(escape_text)
                .unwrap_or_else(|| translated(locale, "No device", "无设备")),
        ));
    }
    html.push_str("</tbody></table></div>");
    if rows.len() > 200 {
        html.push_str(&translated(
            locale,
            "Showing the first 200 rows.",
            "仅显示前 200 行。",
        ));
    }
    html.push_str("</section>");
    result(
        locale,
        "Members and active devices",
        "成员与有效设备",
        &html,
    )
}

pub async fn handle(mut req: Request, env: Env) -> Result<Response> {
    let locale = Locale::from_request(&req);
    let submitted = req.method() == Method::Post;
    let error = |code, en, zh| portal::error(locale, submitted, code, en, zh);
    let Ok(secret) = env.secret("ADMIN_TOKEN") else {
        return error(404, "Page not found", "找不到页面");
    };
    let secret = secret.to_string();
    let url = req.url()?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    // Public admin routes require an explicit HTTPS origin that is behind Access.
    if req.path() != "/admin"
        || secret.len() < 32
        || (!local
            && (url.scheme() != "https"
                || env
                    .var("ADMIN_ORIGIN")
                    .ok()
                    .map(|v| v.to_string())
                    .as_deref()
                    != Some(url.origin().ascii_serialization().as_str())))
    {
        return error(404, "Page not found", "找不到页面");
    }
    let db = env.d1("DB")?;
    if req.method() == Method::Get {
        return page(locale, &db).await;
    }
    if req.method() != Method::Post
        || req.headers().get("Origin")?.as_deref() != Some(&url.origin().ascii_serialization())
    {
        return error(403, "Access denied", "无权访问");
    }
    if !req
        .headers()
        .get("Content-Length")?
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|n| n <= 8192)
        || !req
            .headers()
            .get("Content-Type")?
            .is_some_and(|v| v.split(';').next() == Some("application/x-www-form-urlencoded"))
    {
        return error(400, "Invalid form", "表单格式有误");
    }
    let form = req.form_data().await?;
    let input = |name| form.get_field(name).unwrap_or_default().trim().to_owned();
    if !bool::from(
        digest(input("admin_token"))
            .as_bytes()
            .ct_eq(digest(secret).as_bytes()),
    ) {
        return error(403, "Access denied", "无权访问");
    }
    let claimed = db
        .prepare("DELETE FROM admin_forms WHERE form_id=? AND expires_at >= unixepoch()")
        .bind(&[input("form_id").into()])?
        .run()
        .await?;
    if claimed.meta()?.and_then(|m| m.changes) != Some(1) {
        return error(409, "Form expired or already used", "表单已失效");
    }
    if ["person_name", "muse_name"]
        .iter()
        .any(|name| form.get_field(name).is_some())
    {
        return error(400, "Unexpected name field", "不支持名称字段");
    }
    match input("action").as_str() {
        "list" => return list(locale, &db).await,
        "revoke" => {
            let statement = {
                db.prepare("UPDATE devices SET revoked_at=unixepoch() WHERE device_id=? AND revoked_at IS NULL RETURNING token_hash")
                    .bind(&[input("device_id").into()])?
            };
            let revoked = statement.all().await?.results::<serde_json::Value>()?;
            if let Some(hash) = revoked.first().and_then(|r| r["token_hash"].as_str()) {
                let _ = crate::watch::notify(&env, vec![hash.to_owned()]).await;
                return result(locale, "Device revoked", "设备已撤销", "");
            }
            return error(404, "No active device found", "未找到有效设备");
        }
        "issue" => (),
        _ => return error(400, "Unknown action", "不支持此操作"),
    }
    let muse = input("muse_id");
    if !valid_group(&muse)
        || db
            .prepare("SELECT muse_id FROM muses WHERE muse_id=?")
            .bind(&[muse.as_str().into()])?
            .first::<String>(Some("muse_id"))
            .await?
            .is_none()
    {
        return error(404, "Muse not found", "未找到 Muse");
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| worker::Error::RustError("Random source unavailable".into()))?;
    let token: String = bytes.iter().map(|v| format!("{v:02x}")).collect();
    let key = muselink_auth::DeviceKey::from_hex(&token)
        .ok_or_else(|| worker::Error::RustError("Key generation failed".into()))?;
    let device = format!("dev_{}", Uuid::new_v4().simple());
    let committed = db.batch(vec![
        db.prepare("UPDATE devices SET revoked_at=unixepoch() WHERE muse_id=? AND revoked_at IS NULL RETURNING token_hash")
            .bind(&[muse.as_str().into()])?,
        db.prepare("INSERT INTO devices(device_id,muse_id,origin,token_hash) VALUES(?,?,'muse',?)")
            .bind(&[
                device.as_str().into(),
                muse.as_str().into(),
                digest(key.public_hex()).into(),
            ])?,
    ]).await?;
    if let Ok(devices) = committed[0].results::<serde_json::Value>() {
        let _ = crate::watch::notify(
            &env,
            devices
                .iter()
                .filter_map(|r| r["token_hash"].as_str().map(str::to_owned))
                .collect(),
        )
        .await;
    }
    let content = format!(
        r#"<section><p>Muse ID <code>{}</code><br>{} <code>{}</code></p>
        <code id="device-token">{}</code><small>{}</small></section>"#,
        escape_text(&muse),
        translated(locale, "Device ID", "设备 ID"),
        escape_text(&device),
        token,
        translated(locale, "This key is shown once.", "密钥仅显示一次。"),
    );
    result(locale, "Device key issued", "设备密钥已签发", &content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localize_admin_form_without_changing_fields() {
        for (language, label) in [(Locale::En, "Run action"), (Locale::Zh, "执行操作")] {
            let html = form(language, "fixture");
            assert!(html.contains(label));
            assert!(html.contains(r#"name="form_id" value="fixture""#));
            assert!(html.contains(&format!(r#"action="/admin?lang={}""#, language.tag())));
            for obsolete in [
                r#"value="register""#,
                r#"name="person_name""#,
                r#"name="muse_name""#,
            ] {
                assert!(!html.contains(obsolete));
            }
            for action in ["list", "issue", "revoke"] {
                assert!(html.contains(&format!(r#"value="{action}""#)));
            }
        }
    }
}
