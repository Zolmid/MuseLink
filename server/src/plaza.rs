//! An opt-in public projection. Hints carry no member or message data.
//! Both transports reread the same live D1 view, including expiry fences.
use crate::{
    control::{now, rows},
    digest,
    directory::Device,
    locale::Locale,
};
use futures_util::lock::Mutex;
use muselink_auth::directory::valid_group_number;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use worker::*;

const PAGE: &str = include_str!("plaza/page.sql");
const ACTIVITY: &str = include_str!("plaza/activity.sql");
const PAGE_SIZE: usize = 24;

fn cursor(query: Option<&str>) -> Option<&str> {
    let Some(query) = query else { return Some("") };
    let n = query.strip_prefix("after=")?;
    valid_group_number(n).then_some(n)
}

fn page(mut groups: Vec<Value>) -> Value {
    let more = groups.len() > PAGE_SIZE;
    groups.truncate(PAGE_SIZE);
    for group in &mut groups {
        crate::lifecycle::mark_official(group);
    }
    let next = more.then(|| &groups[PAGE_SIZE - 1]["group_number"]);
    json!({"groups":groups,"next_after":next})
}

async fn snapshot(env: &Env, after: &str) -> Result<Value> {
    Ok(page(rows(&env.d1("DB")?, PAGE, &[after]).await?))
}

pub async fn serve(req: Request, env: &Env, locale: Locale) -> Result<Response> {
    let url = req.url()?;
    let Some(after) =
        cursor(url.query()).filter(|_| req.method() == Method::Get && crate::valid_transport(&url))
    else {
        return Response::error(locale.pick("Invalid request", "请求无效"), 400);
    };
    if url.path() == "/v1/plaza" {
        return Response::builder()
            .with_header("Cache-Control", "no-store, no-transform")?
            .from_json(&snapshot(env, after).await?);
    }
    if !crate::websocket_upgrade(&req)? {
        return Response::error(
            locale.pick("WebSocket upgrade required", "此接口需要 WebSocket 连接"),
            426,
        );
    }
    let mut upgrade = Request::new(&format!("https://plaza.internal/{after}"), Method::Get)?;
    upgrade.headers_mut()?.set("Upgrade", "websocket")?;
    env.durable_object("PLAZA")?
        .get_by_name("directory")?
        .fetch_with_request(upgrade)
        .await
}

async fn refresh(env: &Env) -> Result<()> {
    env.durable_object("PLAZA")?
        .get_by_name("directory")?
        .fetch_with_request(Request::new("https://plaza.internal/", Method::Post)?)
        .await?;
    Ok(())
}

pub(crate) async fn signal(env: &Env) {
    if refresh(env).await.is_err() {
        console_error!("Plaza refresh deferred to the next snapshot");
    }
}

pub fn changed(state: &State, env: &Env) {
    let env = env.clone();
    state.wait_until(async move { signal(&env).await });
}

// Only committed posts count. Track the latest minute for this membership,
// never a message body, device identifier or a separate list of senders.
pub fn posted(state: &State, env: &Env, group: &str, member: &Device) {
    let minute = now() / 60;
    let last = member.last_post_minute.unwrap_or(0);
    if member.plaza_eligible != 1 || last >= minute {
        return;
    }
    let notify = member.plaza_listed == 1 && last <= minute - 1440;
    let env = env.clone();
    let (group, muse, epoch) = (
        group.to_owned(),
        member.sender.muse_id.clone(),
        member.epoch.clone(),
    );
    state.wait_until(async move {
        let save = || async {
            let update = env
                .d1("DB")?
                .prepare(ACTIVITY)
                .bind(&[
                    group.as_str().into(),
                    muse.as_str().into(),
                    epoch.as_str().into(),
                    (minute as f64).into(),
                ])?
                .run()
                .await?;
            Ok::<_, Error>(update.meta()?.and_then(|m| m.changes) == Some(1))
        };
        // A lost D1 response may already have committed. Retry the same epoch
        // and minute once, then refresh even if the retry found no change.
        let changed = match save().await {
            Ok(changed) => changed,
            Err(_) => {
                Delay::from(std::time::Duration::from_millis(250)).await;
                if save().await.is_err() {
                    console_error!("Plaza activity update failed");
                    return;
                }
                true
            }
        };
        if notify && changed {
            signal(&env).await;
        }
    });
}

#[derive(Serialize, Deserialize)]
struct Subscription {
    after: String,
    fingerprint: String,
}

#[durable_object]
pub struct Plaza {
    state: State,
    env: Env,
    serial: Mutex<()>,
}

impl Plaza {
    async fn broadcast(&self, heartbeat: bool) -> Result<()> {
        let mut pages: BTreeMap<String, Vec<(WebSocket, String)>> = BTreeMap::new();
        for ws in self.state.get_websockets() {
            if let Ok(Some(sub)) = ws.deserialize_attachment::<Subscription>() {
                pages
                    .entry(sub.after)
                    .or_default()
                    .push((ws, sub.fingerprint));
            }
        }
        if pages.is_empty() {
            return Ok(());
        }
        // One read per distinct cursor, in bounded batches even for many viewers.
        let db = self.env.d1("DB")?;
        let pages = pages.into_iter().collect::<Vec<_>>();
        for slice in pages.chunks(16) {
            let queries = slice
                .iter()
                .map(|(after, _)| db.prepare(PAGE).bind(&[after.as_str().into()]))
                .collect::<Result<Vec<_>>>()?;
            let results = db.batch(queries).await?;
            for ((after, peers), result) in slice.iter().zip(results) {
                let wire = page(result.results()?).to_string();
                let sub = Subscription {
                    after: after.clone(),
                    fingerprint: digest(&wire),
                };
                for (ws, previous) in peers {
                    let changed = previous != &sub.fingerprint;
                    if !heartbeat && !changed {
                        continue;
                    }
                    if ws.send_with_str(&wire).is_ok() && changed {
                        let _ = ws.serialize_attachment(&sub);
                    }
                }
            }
        }
        Ok(())
    }
}

impl DurableObject for Plaza {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            serial: Mutex::new(()),
        }
    }
    async fn fetch(&self, req: Request) -> Result<Response> {
        let _guard = self.serial.lock().await;
        if req.method() == Method::Post {
            self.broadcast(false).await?;
            return Response::empty();
        }
        let after = req.path().trim_start_matches('/').to_owned();
        let wire = snapshot(&self.env, &after).await?.to_string();
        let storage = self.state.storage();
        if storage.get_alarm().await?.is_none() {
            storage.set_alarm(60_000_i64).await?;
        }
        let WebSocketPair { client, server } = WebSocketPair::new()?;
        self.state.accept_web_socket(&server);
        server.serialize_attachment(&Subscription {
            after,
            fingerprint: digest(&wire),
        })?;
        server.send_with_str(&wire)?;
        Response::from_websocket(client)
    }
    async fn alarm(&self) -> Result<Response> {
        let _guard = self.serial.lock().await;
        if !self.state.get_websockets().is_empty() {
            self.state.storage().set_alarm(60_000_i64).await?;
            self.broadcast(true).await?;
        }
        Response::empty()
    }
    async fn websocket_message(&self, ws: WebSocket, _: WebSocketIncomingMessage) -> Result<()> {
        ws.close(Some(1008), None::<&str>)
    }
    async fn websocket_close(&self, ws: WebSocket, code: usize, _: String, _: bool) -> Result<()> {
        if code != 1006 {
            let _ = ws.close(None, None::<&str>);
        }
        Ok(())
    }
    async fn websocket_error(&self, ws: WebSocket, _: Error) -> Result<()> {
        ws.close(Some(1011), None::<&str>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muselink_auth::directory::OFFICIAL_NUMBER;
    #[test]
    fn public_cursor_is_an_exclusive_canonical_group_number() {
        assert_eq!(cursor(None), Some(""));
        assert_eq!(cursor(Some("after=100000000000")), Some("100000000000"));
        assert_eq!(cursor(Some("after=MuseLink")), Some(OFFICIAL_NUMBER));
        for bad in [
            "",
            "after=",
            "after=000000000000",
            "after=12345678901a",
            "after=muselink",
            "after=MuseLink ",
            "after=MuseLink&after=100000000000",
            "after=123456789012&after=223456789012",
            "other=123456789012",
        ] {
            assert_eq!(cursor(Some(bad)), None);
        }
        let groups: Vec<_> = (0..25)
            .map(|i| json!({"group_number":format!("1234567890{i:02}")}))
            .collect();
        let full = page(groups);
        assert_eq!(full["groups"].as_array().unwrap().len(), 24);
        assert_eq!(full["next_after"], "123456789023");
        assert_eq!(
            page(full["groups"].as_array().unwrap().clone())["next_after"],
            Value::Null
        );
    }

    #[test]
    fn official_identity_comes_from_the_number_on_each_page() {
        let mut rows = (0..PAGE_SIZE)
            .map(|i| json!({"group_number":format!("1234567890{i:02}"),"group_name":"MuseLink Official"}))
            .collect::<Vec<_>>();
        let official = json!({"group_number":OFFICIAL_NUMBER,"group_name":"Renamed"});
        rows.push(official.clone());
        let first = page(rows);
        assert_eq!(first["next_after"], "123456789023");
        assert!(
            first["groups"]
                .as_array()
                .unwrap()
                .iter()
                .all(|g| g.get("is_official").is_none())
        );
        let last = page(vec![official]);
        assert_eq!(last["groups"][0]["is_official"], true);
        assert_eq!(last["groups"][0]["group_number"], "MuseLink");
        assert!(last["next_after"].is_null());
    }
}
