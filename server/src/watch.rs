//! A wake-up hint carries no group, user or message data. D1 is authoritative.
//! A missed hint is harmless: the client also syncs on reconnect and a timer.
use crate::{
    control::{field, now, rows},
    digest,
};
use serde_json::json;
use worker::*;

#[durable_object]
pub struct Watch {
    state: State,
}
impl DurableObject for Watch {
    fn new(state: State, _: Env) -> Self {
        Self { state }
    }
    async fn fetch(&self, mut req: Request) -> Result<Response> {
        let changed = json!({"type":"changed"});
        if req.method() == Method::Post {
            let devices = req.json::<Vec<String>>().await?;
            for hash in devices {
                for ws in self.state.get_websockets_with_tag(&hash) {
                    let _ = ws.send(&changed);
                }
            }
            return Response::empty();
        }
        let Some(hash) = req.headers().get("X-Device-Hash")? else {
            return Response::error("Device required", 403);
        };
        let WebSocketPair { client, server } = WebSocketPair::new()?;
        self.state.accept_websocket_with_tags(&server, &[&hash]);
        server.send(&changed)?;
        Response::from_websocket(client)
    }
    async fn websocket_message(&self, ws: WebSocket, _: WebSocketIncomingMessage) -> Result<()> {
        ws.close(Some(1008), Some("Receive-only"))
    }
    async fn websocket_close(&self, ws: WebSocket, code: usize, _: String, _: bool) -> Result<()> {
        if code != 1006 {
            let _ = ws.close(None, None::<&str>);
        }
        Ok(())
    }
    async fn websocket_error(&self, ws: WebSocket, _: Error) -> Result<()> {
        ws.close(Some(1011), Some("Reconnect"))
    }
}

pub async fn subscribe(req: Request, env: &Env) -> Result<Response> {
    let url = req.url()?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if req.method() != Method::Get
        || url.query().is_some()
        || (url.scheme() != "https" && !local)
        || !req
            .headers()
            .get("Upgrade")?
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
    {
        return Response::error("Signed WebSocket required", 400);
    }
    let auth = req.headers().get("Authorization")?.unwrap_or_default();
    let Some(proof) = auth.strip_prefix("MuseLink ").and_then(|p| {
        muselink_auth::verify_http(p, &url.origin().ascii_serialization(), url.path(), now())
    }) else {
        return Response::error("Valid proof required", 401);
    };
    let hash = digest(proof.public_key);
    let db = env.d1("DB")?;
    if !super::control::claim(&db, &hash, &proof.nonce, proof.expires_at).await? {
        return Response::error("Inactive device or proof", 403);
    }
    let mut upgrade = Request::new("https://watch.internal/", Method::Get)?;
    upgrade.headers_mut()?.set("Upgrade", "websocket")?;
    upgrade.headers_mut()?.set("X-Device-Hash", &hash)?;
    env.durable_object("WATCH")?
        .get_by_name("directory")?
        .fetch_with_request(upgrade)
        .await
}

pub async fn signal(env: &Env, db: &D1Database, recipients: &[String]) -> Result<()> {
    if recipients.is_empty() {
        return Ok(());
    }
    let devices=rows(db,"SELECT token_hash FROM devices WHERE revoked_at IS NULL AND muse_id IN (SELECT value FROM json_each(?))",&[&json!(recipients).to_string()]).await?;
    notify(
        env,
        devices
            .iter()
            .map(|v| field(v, "token_hash").to_owned())
            .collect(),
    )
    .await
}
pub async fn notify(env: &Env, devices: Vec<String>) -> Result<()> {
    if devices.is_empty() {
        return Ok(());
    }
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(json!(devices).to_string().into()));
    let req = Request::new_with_init("https://watch.internal/", &init)?;
    env.durable_object("WATCH")?
        .get_by_name("directory")?
        .fetch_with_request(req)
        .await?;
    Ok(())
}
