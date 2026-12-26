//! A wake-up hint carries no group, user or message data. D1 is authoritative.
//! A missed hint is harmless: the client also syncs on reconnect and a timer.
use crate::{
    control::{field, now, rows},
    digest,
    locale::Locale,
    messages::Msg,
};
use std::collections::BTreeSet;
use worker::*;

const CHANGED: &str = r#"{"type":"changed"}"#;
const RELEASES: &str =
    "CREATE TABLE IF NOT EXISTS watch_releases (version TEXT PRIMARY KEY) STRICT";
const CLAIM_RELEASE: &str = "INSERT OR IGNORE INTO watch_releases (version) VALUES (?)";

// Constructors also run after hibernation. Check once per wake, and keep the
// release claim across wakes and rollbacks without recording any device data.
fn hint_release(state: &State) -> Result<()> {
    let sql = state.storage().sql();
    sql.exec(RELEASES, None)?;
    if sql
        .exec(CLAIM_RELEASE, vec![env!("CARGO_PKG_VERSION").into()])?
        .rows_written()
        != 0
    {
        for ws in state.get_websockets() {
            let _ = ws.send_with_str(CHANGED);
        }
    }
    Ok(())
}

#[durable_object]
pub struct Watch {
    state: State,
}
fn close(ws: WebSocket, code: u16, reason: Msg) -> Result<()> {
    let locale = ws
        .deserialize_attachment::<String>()
        .ok()
        .flatten()
        .as_deref()
        .and_then(Locale::parse)
        .unwrap_or_default();
    ws.close(Some(code), Some(reason.text(locale)))
}

impl DurableObject for Watch {
    fn new(state: State, _: Env) -> Self {
        let _ = hint_release(&state);
        Self { state }
    }
    async fn fetch(&self, mut req: Request) -> Result<Response> {
        if req.method() == Method::Post {
            let devices = req.json::<Vec<String>>().await?;
            for hash in devices {
                for ws in self.state.get_websockets_with_tag(&hash) {
                    let _ = ws.send_with_str(CHANGED);
                }
            }
            return Response::empty();
        }
        let locale = Locale::from_request(&req);
        let Some(hash) = req.headers().get("X-Device-Hash")? else {
            return Msg::DeviceRequired.http(locale, 403);
        };
        let WebSocketPair { client, server } = WebSocketPair::new()?;
        self.state.accept_websocket_with_tags(&server, &[&hash]);
        server.serialize_attachment(locale.tag())?;
        server.send_with_str(CHANGED)?;
        Response::from_websocket(client)
    }
    async fn websocket_message(&self, ws: WebSocket, _: WebSocketIncomingMessage) -> Result<()> {
        close(ws, 1008, Msg::ReceiveOnly)
    }
    async fn websocket_close(&self, ws: WebSocket, code: usize, _: String, _: bool) -> Result<()> {
        if code != 1006 {
            let _ = ws.close(None, None::<&str>);
        }
        Ok(())
    }
    async fn websocket_error(&self, ws: WebSocket, _: Error) -> Result<()> {
        close(ws, 1011, Msg::Reconnect)
    }
}

pub async fn subscribe(req: Request, env: &Env, locale: Locale) -> Result<Response> {
    let url = req.url()?;
    if req.method() != Method::Get
        || url.query().is_some()
        || !crate::valid_transport(&url)
        || !crate::websocket_upgrade(&req)?
    {
        return Msg::SignedSocket.http(locale, 400);
    }
    let auth = req.headers().get("Authorization")?.unwrap_or_default();
    let Some(proof) = auth.strip_prefix("MuseLink ").and_then(|p| {
        muselink_auth::verify_http(p, &url.origin().ascii_serialization(), url.path(), now())
    }) else {
        return Msg::ProofRequired.http(locale, 401);
    };
    let hash = digest(proof.public_key);
    if !crate::device_read_allowed(env, "watch", &hash).await? {
        return Msg::CommandLimit.http(locale, 429);
    }
    let db = env.d1("DB")?;
    if !crate::directory::claim_proof(&db, None, &hash, &proof.nonce, proof.expires_at).await? {
        return Msg::Inactive.http(locale, 403);
    }
    open(env, locale, &hash).await
}

pub(crate) async fn open(env: &Env, locale: Locale, tag: &str) -> Result<Response> {
    let mut upgrade = Request::new("https://watch.internal/", Method::Get)?;
    upgrade.headers_mut()?.set("Upgrade", "websocket")?;
    upgrade.headers_mut()?.set("X-Device-Hash", tag)?;
    upgrade
        .headers_mut()?
        .set("Accept-Language", locale.tag())?;
    env.durable_object("WATCH")?
        .get_by_name("directory")?
        .fetch_with_request(upgrade)
        .await
}

pub async fn signal(env: &Env, db: &D1Database, recipients: &BTreeSet<String>) -> Result<()> {
    if recipients.is_empty() {
        return Ok(());
    }
    let devices = rows(
        db,
        "SELECT token_hash FROM devices WHERE revoked_at IS NULL AND muse_id IN (SELECT value FROM json_each(?))",
        &[&serde_json::to_string(recipients)?],
    ).await?;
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
        .with_body(Some(serde_json::to_string(&devices)?.into()));
    let req = Request::new_with_init("https://watch.internal/", &init)?;
    env.durable_object("WATCH")?
        .get_by_name("directory")?
        .fetch_with_request(req)
        .await?;
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn release_hint_once_across_wakes_and_rollbacks() -> rusqlite::Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        for (version, expected) in [
            ("0.2.2", 1),
            ("0.2.2", 0),
            ("0.2.3", 1),
            ("0.2.2", 0),
            ("0.2.3", 0),
        ] {
            db.execute_batch(RELEASES)?;
            assert_eq!(db.execute(CLAIM_RELEASE, [version])?, expected);
        }
        Ok(())
    }
}
