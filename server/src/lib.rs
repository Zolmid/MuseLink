mod admin;
mod admission;
mod bridge;
mod control;
mod directory;
mod enrollment;
mod lifecycle;
mod protocol;
mod room;
mod watch;
pub use watch::Watch;

use directory::{claim_proof, members};
pub use room::Room;
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::*;

fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_group(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _: Context) -> Result<Response> {
    match route(req, env).await {
        Ok(response) => Ok(response),
        Err(_) => Response::error("Service unavailable", 503),
    }
}

async fn route(req: Request, env: Env) -> Result<Response> {
    let path = req.path();
    if path == "/health" && req.method() == Method::Get {
        return Response::from_json(
            &json!({"service":"muselink","status":"ok","version":env!("CARGO_PKG_VERSION")}),
        );
    }
    let ip = req.headers().get("CF-Connecting-IP")?.unwrap_or_default();
    if !env
        .rate_limiter(if path.starts_with("/v1/") {
            "EDGE_LIMITER"
        } else {
            "LIMITER"
        })?
        .limit(format!(
            "http:{}:{ip}",
            if path.starts_with("/admin") {
                "admin"
            } else {
                "api"
            }
        ))
        .await?
        .success
    {
        return Response::error("Too many requests", 429);
    }
    if path == "/v1/enroll" || path.starts_with("/register/") {
        return enrollment::handle(req, &env, &ip).await;
    }
    if path == "/admin" || path.starts_with("/admin/") {
        return admin::handle(req, env).await;
    }

    if path == "/v1/watch" {
        return watch::subscribe(req, &env).await;
    }
    if path == "/v1/command" {
        return control::command(req, &env).await;
    }
    if path == "/join" && req.method() == Method::Get {
        return Response::builder()
            .with_header("Cache-Control", "no-store, no-transform")?
            .with_header("Referrer-Policy", "no-referrer")?
            .with_header(
                "Content-Security-Policy",
                "default-src 'none'; frame-ancestors 'none'; base-uri 'none'",
            )?
            .from_html(include_str!("join.html"));
    }
    let parts: Vec<_> = path.split('/').collect();
    let ["", "groups", group, endpoint @ ("subscribe" | "members")] = parts.as_slice() else {
        return Response::error("Not found", 404);
    };
    let url = req.url()?;
    let local_http = url.scheme() == "http"
        && match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
    if req.method() != Method::Get
        || !valid_group(group)
        || url.query().is_some()
        || !(url.scheme() == "https" || local_http)
    {
        return Response::error("Invalid request", 400);
    }
    if *endpoint == "subscribe"
        && !req
            .headers()
            .get("Upgrade")?
            .is_some_and(|s| s.eq_ignore_ascii_case("websocket"))
    {
        return Response::error("WebSocket upgrade required", 426);
    }
    let auth = req.headers().get("Authorization")?.unwrap_or_default();
    let origin = url.origin().ascii_serialization();
    let now = (Date::now().as_millis() / 1000) as i64;
    let Some(proof) = auth
        .strip_prefix("MuseLink ")
        .and_then(|wire| muselink_auth::verify_http(wire, &origin, &path, now))
    else {
        return Response::error("Valid MuseLink proof required", 401);
    };
    let hash = digest(proof.public_key.as_bytes());
    let db = env.d1("DB")?;
    if !claim_proof(&db, group, &hash, &proof.nonce, proof.expires_at).await? {
        return Response::error("Forbidden", 403);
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
        .set("X-Device-Key", &proof.public_key)?;
    env.durable_object("ROOMS")?
        .get_by_name(group)?
        .fetch_with_request(upgrade)
        .await
}
