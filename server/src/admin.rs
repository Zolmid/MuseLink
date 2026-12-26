//! Invite-only operator console. The browser never stores a session or a device secret.
//! Protect /admin at the Cloudflare edge as well as requiring the Worker secret.
use crate::{digest, valid_group};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use uuid::Uuid;
use worker::{D1Database, Env, Method, Request, Response, Result};

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

async fn page(db: &D1Database, content: &str) -> Result<Response> {
    let form_id = Uuid::new_v4().to_string();
    db.batch(vec![
        db.prepare("DELETE FROM admin_forms WHERE rowid IN (SELECT rowid FROM admin_forms WHERE expires_at < unixepoch() LIMIT 64)"),
        db.prepare("INSERT INTO admin_forms VALUES(?,unixepoch()+600)").bind(&[form_id.as_str().into()])?,
    ]).await?;
    let mut response = Response::from_html(
        include_str!("admin.html")
            .replace("{{form_id}}", &form_id)
            .replace("<!--result-->", content),
    )?;
    let headers = response.headers_mut();
    headers.set("Cache-Control", "private, no-store, no-transform")?;
    headers.set("Referrer-Policy", "no-referrer")?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("Content-Security-Policy","default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'")?;
    Ok(response)
}

#[derive(Deserialize)]
struct Row {
    person_name: String,
    muse_name: String,
    muse_id: String,
    group_id: Option<String>,
    device_id: Option<String>,
}

async fn list(db: &D1Database) -> Result<Response> {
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
    let mut html = String::from(
        "<section><h2>成员与有效设备</h2><div class=scroll><table><thead><tr><th>主人 / Muse</th><th>群 ID</th><th>Muse ID</th><th>设备 ID</th></tr></thead><tbody>",
    );
    for row in rows.iter().take(200) {
        html.push_str(&format!(
            "<tr><td>{} / {}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape(&row.person_name),
            escape(&row.muse_name),
            escape(row.group_id.as_deref().unwrap_or("未入群")),
            escape(&row.muse_id),
            escape(row.device_id.as_deref().unwrap_or("无设备"))
        ));
    }
    html.push_str("</tbody></table></div>");
    if rows.len() > 200 {
        html.push_str("<p>仅显示前 200 行。</p>");
    }
    html.push_str("</section>");
    page(db, &html).await
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

pub async fn handle(mut req: Request, env: Env) -> Result<Response> {
    let Ok(secret) = env.secret("ADMIN_TOKEN") else {
        return Response::error("Disabled", 404);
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
        return Response::error("Disabled", 404);
    }
    let db = env.d1("DB")?;
    if req.method() == Method::Get {
        return page(&db, "").await;
    }
    if req.method() != Method::Post
        || req.headers().get("Origin")?.as_deref() != Some(&url.origin().ascii_serialization())
    {
        return Response::error("Forbidden", 403);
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
        return Response::error("Expected a small URL-encoded form", 400);
    }
    let form = req.form_data().await?;
    let input = |name| form.get_field(name).unwrap_or_default().trim().to_owned();
    if !bool::from(
        digest(input("admin_token"))
            .as_bytes()
            .ct_eq(digest(secret).as_bytes()),
    ) {
        return Response::error("Forbidden", 403);
    }
    let claimed = db
        .prepare("DELETE FROM admin_forms WHERE form_id=? AND expires_at >= unixepoch()")
        .bind(&[input("form_id").into()])?
        .run()
        .await?;
    if claimed.meta()?.and_then(|m| m.changes) != Some(1) {
        return Response::error("Form expired or already used. Reload /admin.", 409);
    }
    let action = input("action");
    let group = input("group_id");
    let group_name = input("group_name");
    let mut muse = input("muse_id");
    let mut ops = Vec::new();
    match action.as_str() {
        "list" => return list(&db).await,
        "revoke" => {
            let statement = {
                db.prepare("UPDATE devices SET revoked_at=unixepoch() WHERE device_id=? AND revoked_at IS NULL RETURNING token_hash")
                    .bind(&[input("device_id").into()])?
            };
            let revoked = statement.all().await?.results::<serde_json::Value>()?;
            if let Some(hash) = revoked.first().and_then(|r| r["token_hash"].as_str()) {
                let _ = crate::watch::notify(&env, vec![hash.to_owned()]).await;
                return page(
                    &db,
                    "<section>已撤销权限。下次收发消息时会重新核对。</section>",
                )
                .await;
            }
            return Response::error("No active device or membership found", 404);
        }
        "register" | "issue" => (),
        _ => return Response::error("Unknown action", 400),
    }
    let valid_name =
        |s: &str| (1..=128).contains(&s.chars().count()) && !s.chars().any(char::is_control);
    if action == "register" {
        let person = new_id("p");
        muse = new_id("mu");
        let owner = input("person_name");
        let name = input("muse_name");
        if !valid_name(&owner) || !valid_name(&name) {
            return Response::error("Invalid name", 400);
        }
        ops.push(
            db.prepare("INSERT INTO people(person_id,person_name) VALUES(?,?)")
                .bind(&[person.as_str().into(), owner.into()])?,
        );
        ops.push(
            db.prepare("INSERT INTO muses(muse_id,person_id,muse_name) VALUES(?,?,?)")
                .bind(&[muse.as_str().into(), person.into(), name.into()])?,
        );
    } else if !valid_group(&muse)
        || db
            .prepare("SELECT muse_id FROM muses WHERE muse_id=?")
            .bind(&[muse.as_str().into()])?
            .first::<String>(Some("muse_id"))
            .await?
            .is_none()
    {
        return Response::error("Unknown Muse", 404);
    }
    if action == "register" && !group.is_empty() {
        // Explicit loopback-only legacy fixtures for v0.1 migration regression.
        if !local
            || env
                .var("LEGACY_FIXTURES")
                .map(|v| v.to_string())
                .unwrap_or_default()
                != "1"
        {
            return Response::error("Register without a group. Use the signed group API.", 400);
        }
        if !valid_group(&group) || !valid_name(&group_name) {
            return Response::error("Invalid group ID or name", 400);
        }
        ops.push(db.prepare("INSERT INTO chat_groups(group_id,group_name) VALUES(?,?) ON CONFLICT(group_id) DO NOTHING")
            .bind(&[group.as_str().into(),group_name.into()])?);
        ops.push(
            db.prepare(
                "INSERT INTO memberships(group_id,muse_id) SELECT group_id,?2 FROM chat_groups WHERE group_id=?1 AND owner_muse_id IS NULL AND dissolved_at IS NULL ON CONFLICT DO NOTHING",
            )
            .bind(&[group.into(), muse.as_str().into()])?,
        );
    }
    if action == "issue" {
        ops.push(
            db.prepare(
                "UPDATE devices SET revoked_at=unixepoch() WHERE muse_id=? AND revoked_at IS NULL RETURNING token_hash",
            )
            .bind(&[muse.as_str().into()])?,
        );
    }

    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| worker::Error::RustError("Random source unavailable".into()))?;
    let token: String = bytes.iter().map(|v| format!("{v:02x}")).collect();
    let key = muselink_auth::DeviceKey::from_hex(&token)
        .ok_or_else(|| worker::Error::RustError("Key generation failed".into()))?;
    let device = new_id("dev");
    ops.push(
        db.prepare("INSERT INTO devices(device_id,muse_id,origin,token_hash) VALUES(?,?,'muse',?)")
            .bind(&[
                device.as_str().into(),
                muse.as_str().into(),
                digest(key.public_hex()).into(),
            ])?,
    );
    let committed = db.batch(ops).await?;
    if action == "issue"
        && let Ok(devices) = committed[0].results::<serde_json::Value>()
    {
        let _ = crate::watch::notify(
            &env,
            devices
                .iter()
                .filter_map(|r| r["token_hash"].as_str().map(str::to_owned))
                .collect(),
        )
        .await;
    }
    page(&db,&format!(
        r#"<section class="notice"><h2>已签发 Muse 设备凭据</h2><p>Muse ID <code>{muse}</code><br>设备 ID <code>{device}</code></p>
        <p>请立即保存到本机权限为 0600 的令牌文件。此页仅显示一次，请勿刷新或转发截图。</p><code id="device-token">{token}</code></section>"#
    )).await
}
