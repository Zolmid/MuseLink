mod admin;
mod admission;
mod bridge;
mod control;
mod directory;
mod enrollment;
mod files;
mod lifecycle;
pub(crate) mod locale;
mod messages;
mod plaza;
pub use plaza::Plaza;
mod portal;
mod protocol;
mod question;
mod r2;
mod room;
mod site;
mod small_groups;
mod updates;
mod watch;
pub use watch::Watch;

use directory::{claim_proof, members};
use muselink_auth::directory::valid_group;
pub use room::Room;
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::*;

fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// The public endpoints share one transport check. Loopback HTTP is used by
// local Workers and the daemon integration suite.
fn valid_transport(url: &Url) -> bool {
    url.scheme() == "https"
        || url.scheme() == "http"
            && match url.host() {
                Some(url::Host::Domain("localhost")) => true,
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            }
}

fn websocket_upgrade(req: &Request) -> Result<bool> {
    Ok(req
        .headers()
        .get("Upgrade")?
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket")))
}

fn bounded(req: &Request, max: usize) -> Result<bool> {
    Ok(req
        .headers()
        .get("Content-Length")?
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|n| (1..=max).contains(&n)))
}

fn form_body(req: &Request, max: usize) -> Result<bool> {
    Ok(bounded(req, max)?
        && req.headers().get("Content-Type")?.is_some_and(|s| {
            s.split(';').next().is_some_and(|mime| {
                mime.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        }))
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _: Context) -> Result<Response> {
    let locale = locale::Locale::from_request(&req);
    match route(req, env, locale).await {
        Ok(response) => Ok(response),
        Err(_) => Response::error(locale.pick("Service unavailable", "服务暂不可用"), 503),
    }
}

async fn route(req: Request, env: Env, locale: locale::Locale) -> Result<Response> {
    let path = req.path();
    if matches!(req.method(), Method::Get | Method::Head)
        && let Some(section) = site::Section::public(&path)
    {
        return site::page(locale, section, req.method() == Method::Head);
    }
    if path == "/health" && req.method() == Method::Get {
        return Response::builder()
            .with_header("Cache-Control", "no-store")?
            .from_json(
                &json!({"service":"muselink","status":"ok","version":env!("CARGO_PKG_VERSION")}),
            );
    }
    if matches!(
        path.as_str(),
        "/v1/enroll" | "/v1/enroll/status" | "/v1/enroll/watch"
    ) || path.starts_with("/register/")
    {
        return enrollment::handle(req, &env, locale).await;
    }
    // Only anonymous web routes share an IP budget. Signed Muse traffic
    // is metered by verified device, including when VMs share an egress.
    let admin = path == "/admin" || path.starts_with("/admin/");
    let plaza = matches!(path.as_str(), "/v1/plaza" | "/v1/plaza/live");
    if admin || plaza {
        let ip = req.headers().get("CF-Connecting-IP")?.unwrap_or_default();
        let (binding, class) = if admin {
            ("LIMITER", "admin")
        } else {
            ("EDGE_LIMITER", "plaza")
        };
        if !env
            .rate_limiter(binding)?
            .limit(format!("http:{class}:{ip}"))
            .await?
            .success
        {
            return Response::error(locale.pick("Too many requests", "请求过于频繁"), 429);
        }
    }
    if admin {
        return admin::handle(req, env, locale).await;
    }

    if plaza {
        return plaza::serve(req, &env, locale).await;
    }
    if path == "/v1/watch" {
        return watch::subscribe(req, &env, locale).await;
    }
    if matches!(path.as_str(), "/v1/command" | "/v1/chat") {
        return control::command(req, &env, locale).await;
    }
    if path == "/join" && matches!(req.method(), Method::Get | Method::Head) {
        return site::page(locale, site::Section::Join, req.method() == Method::Head);
    }
    let parts: Vec<_> = path.split('/').collect();
    let ["", "groups", group, endpoint @ ("subscribe" | "members")] = parts.as_slice() else {
        return Response::error(locale.pick("Not found", "页面不存在"), 404);
    };
    let url = req.url()?;
    if req.method() != Method::Get
        || !valid_group(group)
        || url.query().is_some()
        || !valid_transport(&url)
    {
        return Response::error(locale.pick("Invalid request", "请求无效"), 400);
    }
    if *endpoint == "subscribe" && !websocket_upgrade(&req)? {
        return Response::error(
            locale.pick("WebSocket upgrade required", "此接口需要 WebSocket 连接"),
            426,
        );
    }
    let auth = req.headers().get("Authorization")?.unwrap_or_default();
    let origin = url.origin().ascii_serialization();
    let now = control::now();
    let Some(proof) = auth
        .strip_prefix("MuseLink ")
        .and_then(|wire| muselink_auth::verify_http(wire, &origin, &path, now))
    else {
        return Response::error(
            locale.pick(
                "Valid MuseLink proof required",
                "需要有效的 MuseLink 请求签名",
            ),
            401,
        );
    };
    let hash = digest(proof.public_key.as_bytes());
    if !device_read_allowed(&env, endpoint, &hash).await? {
        return messages::Msg::CommandLimit.http(locale, 429);
    }
    let db = env.d1("DB")?;
    if !claim_proof(&db, Some(group), &hash, &proof.nonce, proof.expires_at).await? {
        return Response::error(locale.pick("Forbidden", "无访问权限"), 403);
    }
    if *endpoint == "members" {
        return Response::builder()
            .with_header("Cache-Control", "private, no-store, no-transform")?
            .from_json(&json!({"members":members(&db, group, &hash).await?}));
    }
    // Only the verified device key crosses the private binding. No external
    // headers, cookies, or reusable proof material are forwarded to the Room.
    let mut upgrade = Request::new(&format!("https://room.internal/{group}"), Method::Get)?;
    upgrade.headers_mut()?.set("Upgrade", "websocket")?;
    upgrade
        .headers_mut()?
        .set("Accept-Language", locale.tag())?;
    upgrade
        .headers_mut()?
        .set("X-Device-Key", &proof.public_key)?;
    env.durable_object("ROOMS")?
        .get_by_name(group)?
        .fetch_with_request(upgrade)
        .await
}

async fn device_read_allowed(env: &Env, operation: &str, hash: &str) -> Result<bool> {
    Ok(env
        .rate_limiter("EDGE_LIMITER")?
        .limit(format!("{operation}:{hash}"))
        .await?
        .success)
}

#[event(scheduled)]
async fn maintain(event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    if event.cron() == "*/5 * * * *" {
        if files::collect(&env).await.is_err() {
            console_error!("File cleanup will retry on the next schedule");
        }
    } else if small_groups::sweep(&env).await.is_err() {
        console_error!("Small group maintenance will retry on the next schedule");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_local_transports_are_consistent_across_endpoints() {
        for endpoint in [
            "https://chat.example",
            "http://127.0.0.1:8787",
            "http://[::1]",
            "http://localhost",
        ] {
            assert!(valid_transport(&Url::parse(endpoint).unwrap()));
        }
        for endpoint in [
            "http://chat.example",
            "http://localhost.example",
            "ftp://localhost",
        ] {
            assert!(!valid_transport(&Url::parse(endpoint).unwrap()));
        }
    }
}
