//! Against disposable local Wrangler state only. Set MUSELINK_TEST_SERVER and
//! MUSELINK_TEST_ADMIN, then cargo test --test local_cloudflare -- --ignored.
#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, TryStreamExt};
use muselink_auth::DeviceKey;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;
use tokio::{
    net::UnixStream,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest, protocol::frame::coding::CloseCode},
};
use tokio_util::codec::{Framed, LinesCodec};
use uuid::Uuid;

fn local_port() -> Result<u16> {
    // Derive every URL from a numeric port. Never send credentials to a supplied URL.
    env::var("MUSELINK_TEST_SERVER")?
        .trim_end_matches('/')
        .strip_prefix("http://127.0.0.1:")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p > 0)
        .context("expected http://127.0.0.1:PORT")
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?)
}

async fn register(port: u16, group: &str, name: &str) -> Result<TempDir> {
    let origin = format!("http://127.0.0.1:{port}");
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|_| anyhow::anyhow!("fixture entropy unavailable"))?;
    let token = hex::encode(seed);
    let key = DeviceKey::from_hex(&token).context("invalid test key")?;
    let pending: Value = signed_post(
        port,
        &key,
        "/v1/enroll",
        &json!({"muse_name":name,"owner_authorized":true}),
    )?
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
    ensure!(pending["status"] == "pending", "registration did not start");
    let url = pending["approval_url"]
        .as_str()
        .context("missing approval URL")?;
    ensure!(
        url.strip_prefix(&format!("{origin}/register/"))
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())),
        "unexpected approval URL"
    );
    let client = http()?;
    let page = client
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(page.status().is_success(), "activation page unavailable");
    let page = page.text().await.map_err(reqwest::Error::without_url)?;
    let confirmation = page
        .split_once(r#"name="confirmation" value=""#)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(value, _)| value)
        .context("missing confirmation field")?;
    let activated = client
        .post(url)
        .header("Origin", &origin)
        .form(&[("confirm", "yes"), ("confirmation", confirmation)])
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        activated.status().is_success(),
        "activation returned {}",
        activated.status()
    );
    let dir = device_home(port, &token)?;
    if !group.is_empty() {
        let joined = command(
            port,
            &dir,
            write_op(json!({"op":"join","group_id":group,"confirmed":true})),
        )
        .await?;
        ensure!(joined["op"] == "join", "join failed: {}", joined["code"]);
    }
    Ok(dir)
}

async fn group_owner(port: u16, name: &str) -> Result<(TempDir, String)> {
    let owner = register(port, "", name).await?;
    let created = command(
        port,
        &owner,
        write_op(json!({"op":"create","group_name":Uuid::new_v4().simple().to_string()})),
    )
    .await?;
    let group = created["group_id"]
        .as_str()
        .context("group creation failed")?;
    Ok((owner, group.to_owned()))
}

async fn admin_form(port: u16) -> Result<(reqwest::RequestBuilder, String, String)> {
    let origin = format!("http://127.0.0.1:{port}");
    let admin = env::var("MUSELINK_TEST_ADMIN")
        .ok()
        .filter(|s| !s.is_empty())
        .context("missing MUSELINK_TEST_ADMIN")?;
    let client = http()?;
    let url = format!("{origin}/admin");
    let page = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let (form_id, _) = page
        .split_once(r#"name="form_id" value=""#)
        .and_then(|(_, s)| s.split_once('"'))
        .filter(|(v, _)| !v.is_empty())
        .context("admin form missing form_id")?;
    Ok((
        client.post(&url).header("Origin", origin),
        form_id.to_owned(),
        admin,
    ))
}

#[tokio::test]
#[ignore = "requires a disposable local Wrangler server"]
async fn admin_rejects_registration_and_manual_names() -> Result<()> {
    let port = local_port()?;
    for (action, name_field) in [
        ("register", None),
        ("register", Some("muse_name")),
        ("list", Some("person_name")),
        ("issue", Some("muse_name")),
    ] {
        let (request, form_id, admin) = admin_form(port).await?;
        let mut fields = vec![
            ("form_id", form_id.as_str()),
            ("admin_token", admin.as_str()),
            ("action", action),
        ];
        if let Some(field) = name_field {
            fields.push((field, "manual"));
        }
        let rejected = request.form(&fields).send().await?;
        assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    }
    Ok(())
}

async fn rotate(port: u16, existing: &str) -> Result<TempDir> {
    let (request, form_id, admin) = admin_form(port).await?;
    let submit = request.form(&[
        ("form_id", form_id.as_str()),
        ("admin_token", admin.as_str()),
        ("action", "issue"),
        ("muse_id", existing),
    ]);
    let html = submit
        .try_clone()
        .context("form is not reusable")?
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let token = html
        .split_once(r#"<code id="device-token">"#)
        .and_then(|(_, s)| s.split_once("</code>"))
        .map(|(s, _)| s)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("rotation did not return a device token")?;
    let repeated = submit.send().await?;
    assert_eq!(repeated.status(), reqwest::StatusCode::CONFLICT);
    device_home(port, token)
}

fn device_home(port: u16, token: &str) -> Result<TempDir> {
    let dir = tempfile::tempdir_in("/tmp")?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    let root = dir.path().display();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.path().join("token"))?
        .write_all(token.as_bytes())?;
    fs::write(
        dir.path().join("config.toml"),
        format!(
            r#"
server = "ws://127.0.0.1:{port}"
token_file = "{root}/token"
socket_path = "{root}/bridge.sock"
"#
        ),
    )?;
    Ok(dir)
}

struct Daemon(Child, PathBuf);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    fn start(dir: &Path) -> Result<Self> {
        let child = Command::new(env!("CARGO_BIN_EXE_muselink"))
            .env_remove("MUSELINK_TEST_ADMIN")
            .env("HOME", dir)
            .arg("daemon")
            .arg(dir.join("config.toml"))
            .spawn()?;
        Ok(Self(child, dir.join("bridge.sock")))
    }

    // One request per connection, including a fresh connection for each ACK.
    async fn request(&self, req: Value) -> Result<Value> {
        timeout(Duration::from_secs(20), async {
            loop {
                let stream = match UnixStream::connect(&self.1).await {
                    Ok(stream) => stream,
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) =>
                    {
                        sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                let mut lines = Framed::new(stream, LinesCodec::new_with_max_length(128 * 1024));
                lines.send(req.to_string()).await?;
                let reply: Value =
                    serde_json::from_str(&lines.try_next().await?.context("missing reply")?)?;
                if reply["code"] == "offline"
                    || (req["op"] == "pull" && reply == json!({"op":"end","count":0}))
                {
                    sleep(Duration::from_millis(50)).await;
                    continue;
                }
                ensure!(reply["op"] != "error", "daemon error {}", reply["code"]);
                if req["op"] == "pull" {
                    assert_eq!(reply["op"], "msg");
                    let end: Value =
                        serde_json::from_str(&lines.try_next().await?.context("missing end")?)?;
                    assert_eq!(end, json!({"op":"end","count":1}));
                }
                return Ok(reply);
            }
        })
        .await
        .with_context(|| format!("timed out waiting for {}", req["op"]))?
    }

    async fn hook_pull(&self) -> Result<Value> {
        self.cli_pull(json!({"op":"pull","limit":50})).await
    }

    async fn cli_pull(&self, request: Value) -> Result<Value> {
        let batch = self.cli_request(request).await?;
        assert_eq!(batch["count"], 1);
        ensure!(batch["receipt"].is_string(), "no receipt");
        Ok(batch)
    }

    async fn cli_request(&self, request: Value) -> Result<Value> {
        use tokio::io::AsyncWriteExt;
        let mut cli = tokio::process::Command::new(env!("CARGO_BIN_EXE_muselink"))
            .arg("request")
            .env_remove("MUSELINK_TEST_ADMIN")
            .env("MUSELINK_SOCKET", &self.1)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        cli.stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .await?;
        let out = cli.wait_with_output().await?;
        ensure!(out.status.success(), "CLI request failed");
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    // Exercise an ordinary write through MCP, then retry the same operation
    // over the flat socket API. One-time secrets have distinct retry rules.
    async fn mcp_receipt(&self, body: Value) -> Result<Value> {
        let request = write_op(body);
        let mut args = request.as_object().context("command fields")?.clone();
        let op = args.remove("op").context("command op")?;
        let id = args.remove("operation_id").context("operation ID")?;
        let receipt = mcp_tool(
            Path::new(env!("CARGO_BIN_EXE_muselink")),
            &self.1,
            "group_command",
            json!({"op":op,"operation_id":id,"args":args}),
        )
        .await?;
        ensure!(receipt["op"] == op, "{op} rejected via MCP");
        ensure!(
            self.request(request).await? == receipt,
            "{op} retry changed its result"
        );
        Ok(receipt)
    }

    async fn receive(&self, posted: &Value, via_mcp: bool) -> Result<Value> {
        let frame = self.request(json!({"op":"pull","limit":50})).await?;
        let msg = &frame["data"];
        assert_eq!(msg["msg_id"], posted["msg_id"]);
        assert_eq!(msg["seq"], posted["seq"]);
        let ack = if via_mcp {
            timeout(
                Duration::from_secs(10),
                mcp_ack(&self.1, &msg["msg_id"], &Value::Null),
            )
            .await??
        } else {
            self.request(json!({"op":"ack","msg_ids":[msg["msg_id"]]}))
                .await?
        };
        assert_eq!(ack, json!({"op":"acked","count":1}));
        let unread = self.request(json!({"op":"unread_count"})).await?;
        assert_eq!(unread["op"], "unread_count");
        assert_eq!(unread["count"], 0);
        Ok(msg.clone())
    }
}

// Simulate a worker acknowledging the envelope delivered by a separate hook.
async fn mcp_ack(socket: &Path, id: &Value, receipt: &Value) -> Result<Value> {
    mcp_tool(
        Path::new(env!("CARGO_BIN_EXE_muselink")),
        socket,
        "group_ack",
        json!({"msg_ids":[id],"receipt":receipt}),
    )
    .await
}

async fn mcp_tool(executable: &Path, socket: &Path, name: &str, args: Value) -> Result<Value> {
    let mut cmd = tokio::process::Command::new(executable);
    cmd.env_remove("MUSELINK_CONFIG")
        .env("MUSELINK_SOCKET", socket);
    mcp_with_env(cmd, name, args).await
}

async fn mcp_with_env(mut cmd: tokio::process::Command, name: &str, args: Value) -> Result<Value> {
    let mut child = cmd
        .arg("mcp")
        .env_remove("MUSELINK_TEST_ADMIN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let io = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    let mut rpc = Framed::new(io, LinesCodec::new_with_max_length(128 * 1024));
    let mut result = Value::Null;
    for req in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"muselink-test","version":"1"}
        }}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":name,"arguments":args
        }}),
    ] {
        rpc.send(req.to_string()).await?;
        if req["id"].is_null() {
            continue;
        }
        let response: Value = serde_json::from_str(&rpc.try_next().await?.context("MCP exited")?)?;
        assert_eq!(response["id"], req["id"]);
        ensure!(
            response["error"].is_null(),
            "MCP call failed: {}",
            req["method"]
        );
        result = response["result"].clone();
        if req["id"] == 1 {
            assert!(result["capabilities"]["tools"].is_object());
        } else if req["id"] == 2 {
            let tools = result["tools"].as_array().context("no MCP tools")?;
            for name in [
                "group_ack",
                "group_pull",
                "group_post",
                "group_unread_count",
                "group_members",
                "group_command",
                "group_history",
            ] {
                assert!(tools.iter().any(|tool| tool["name"] == name));
            }
        }
    }
    drop(rpc);
    ensure!(child.wait().await?.success(), "MCP exited unsuccessfully");
    ensure!(result["isError"] != true, "{name} failed");
    Ok(serde_json::from_str(
        result["content"][0]["text"]
            .as_str()
            .context("missing MCP output")?,
    )?)
}

#[tokio::test]
#[ignore = "requires a disposable local Wrangler server"]
async fn two_devices_and_offline_replay() -> Result<()> {
    let port = local_port()?;
    let (a, group) = group_owner(port, "Alice").await?;
    let open = command(
        port,
        &a,
        write_op(
            json!({"op":"update","group_id":group,"version":1,"is_public":true,"join_mode":"open"}),
        ),
    )
    .await?;
    ensure!(open["op"] == "update", "group update failed");
    let b = register(port, &group, "Bob").await?;
    let alice = Daemon::start(a.path())?;
    let bob = Daemon::start(b.path())?;
    let roster = bob
        .request(json!({"op":"members","group_id":group}))
        .await?;
    assert_eq!(roster["op"], "members");
    let members = roster["members"].as_array().context("missing members")?;
    assert_eq!(members.len(), 2);
    for name in ["Alice", "Bob"] {
        assert!(members.iter().any(|m| m["muse_name"] == name));
    }

    // Real enrollment, opening a group and joining it also populate the
    // personal inbox. Check and acknowledge those events before testing chat.
    for (device, expected) in [
        (&alice, &["group_updated", "member_joined"][..]),
        (&bob, &["member_joined"][..]),
    ] {
        for kind in expected {
            let frame = device
                .request(json!({"op":"pull","personal_only":true,"limit":1}))
                .await?;
            let event = &frame["data"];
            assert_eq!(event["scope"], "personal");
            assert_eq!(event["group_id"], group);
            assert_eq!(event["subtype"], *kind);
            let ack = device
                .request(json!({"op":"ack","msg_ids":[event["msg_id"]]}))
                .await?;
            assert_eq!(ack, json!({"op":"acked","count":1}));
        }
    }

    let same_delivery = |mut sender: Value, mut recipient: Value| {
        let sender_epoch = sender.as_object_mut().unwrap().remove("epoch").unwrap();
        let recipient_epoch = recipient.as_object_mut().unwrap().remove("epoch").unwrap();
        assert_ne!(sender_epoch, recipient_epoch);
        for (name, epoch) in [("Alice", sender_epoch), ("Bob", recipient_epoch)] {
            assert!(
                members
                    .iter()
                    .any(|m| m["muse_name"] == name && m["epoch"] == epoch)
            );
        }
        assert_eq!(sender, recipient);
    };
    let post = |text: &str| {
        json!({"op":"post","data":{
            "group_id":group,"client_msg_id":Uuid::new_v4().to_string(),"text":text
        }})
    };
    let text = "  你好\nMuseLink  ";
    let req = post(text);
    let first = alice.request(req.clone()).await?;
    assert_eq!(first["op"], "posted");
    let echo = alice.receive(&first, false).await?;
    assert_eq!(echo["text"], text);
    assert_eq!(echo["group_id"], group);
    assert_eq!(echo["origin"], "muse");
    assert_eq!(echo["sender"]["muse_name"], "Alice");
    same_delivery(echo, bob.receive(&first, true).await?);

    let retry = alice.request(req).await?;
    assert_eq!(retry["op"], "posted");
    assert_eq!(retry["msg_id"], first["msg_id"]);
    assert_eq!(retry["seq"], first["seq"]);
    drop(bob);
    let second = alice.request(post("offline")).await?;
    assert_eq!(second["op"], "posted");
    assert_eq!(
        second["seq"],
        first["seq"].as_u64().context("missing seq")? + 1
    );
    let echo = alice.receive(&second, false).await?;
    assert_eq!(echo["text"], "offline");
    let restarted = Daemon::start(b.path())?;
    same_delivery(echo, restarted.receive(&second, false).await?);

    // A worker can finish posting but stop before it acknowledges the trigger.
    let reply = json!({"op":"post","data":{"group_id":group,"reply_to":second["msg_id"],"text":"received"}});
    let posted = restarted.request(reply.clone()).await?;
    assert_eq!(posted["seq"], 3);
    let mut sender = restarted.receive(&posted, false).await?;
    let mut recipient = alice.receive(&posted, false).await?;
    assert_eq!(sender["replied_to_me"], false);
    assert_eq!(recipient["replied_to_me"], true);
    for key in ["replied_to_me", "epoch", "notify"] {
        sender.as_object_mut().unwrap().remove(key);
        recipient.as_object_mut().unwrap().remove(key);
    }
    assert_eq!(sender, recipient);
    drop(restarted);
    let worker = Daemon::start(b.path())?;
    assert_eq!(worker.request(reply).await?, posted);
    assert_eq!(
        worker.request(json!({"op":"unread_count"})).await?["count"],
        0
    );
    Ok(())
}

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_json(ws: &mut Socket) -> Result<Value> {
    let Message::Text(text) = ws.try_next().await?.context("closed before JSON")? else {
        anyhow::bail!("expected a JSON message");
    };
    Ok(serde_json::from_str(&text)?)
}

async fn expect_policy_close(ws: &mut Socket) -> Result<()> {
    let Some(Message::Close(Some(frame))) = ws.try_next().await? else {
        anyhow::bail!("expected a policy close");
    };
    assert_eq!(frame.code, CloseCode::Policy);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable local Wrangler server"]
async fn one_time_requests_and_session_bound_frames() -> Result<()> {
    let port = local_port()?;
    let (device, group) = group_owner(port, "One-time fixture").await?;
    let key = DeviceKey::from_hex(&fs::read_to_string(device.path().join("token"))?)
        .context("invalid test device key")?;
    let origin = format!("http://127.0.0.1:{port}");
    let authorization = |path: &str| -> Result<String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let proof = key.http_proof(&origin, path, now, &Uuid::new_v4().to_string());
        Ok(format!("MuseLink {proof}"))
    };
    let path = format!("/groups/{group}/members");
    let request = http()?
        .get(format!("{origin}{path}"))
        .header("Authorization", authorization(&path)?);
    let first = request
        .try_clone()
        .context("members request")?
        .send()
        .await?;
    assert_eq!(first.status(), 200);
    let members: Value = first.json().await?;
    assert_eq!(
        members["members"]
            .as_array()
            .context("missing members")?
            .len(),
        1
    );
    let repeated = request.send().await?;
    assert!(matches!(repeated.status().as_u16(), 401 | 403 | 409));

    let once = http()?
        .get(format!("{origin}{path}"))
        .header("Authorization", authorization(&path)?);
    let (a, b) = tokio::try_join!(once.try_clone().unwrap().send(), once.send())?;
    let mut statuses = [a.status().as_u16(), b.status().as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 403]);

    let subscribe = || async {
        let path = format!("/groups/{group}/subscribe");
        let mut request = format!("ws://127.0.0.1:{port}{path}").into_client_request()?;
        let mut auth =
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&authorization(&path)?)?;
        auth.set_sensitive(true);
        request.headers_mut().insert("Authorization", auth);
        let (mut ws, _) = connect_async(request).await?;
        let challenge = next_json(&mut ws).await?;
        assert_eq!(challenge["type"], "challenge");
        let session = challenge["session_id"]
            .as_str()
            .context("missing challenge")?;
        Uuid::parse_str(session)?;
        Ok::<_, anyhow::Error>((ws, session.to_owned()))
    };
    timeout(Duration::from_secs(25), async {
        let (mut ws, session) = subscribe().await?;
        let epoch = members["members"][0]["epoch"]
            .as_str()
            .context("missing membership epoch")?;
        let resume = json!({"type":"resume","since_seq":0,"epoch":epoch}).to_string();
        let start = key.sign_frame(&group, &session, 1, &resume);
        ws.send(Message::text(start.clone())).await?;
        assert_eq!(next_json(&mut ws).await?, json!({"type":"ready","seq":0}));
        let payload = json!({"type":"post","client_msg_id":"fixture-1","text":"hello"}).to_string();
        let post = key.sign_frame(&group, &session, 2, &payload);
        ws.send(Message::text(post.clone())).await?;
        let only = next_json(&mut ws).await?;
        assert_eq!(only["seq"], 1);
        assert_eq!(only["text"], "hello");
        let receipt = next_json(&mut ws).await?;
        assert_eq!(receipt["type"], "posted");
        assert_eq!(receipt["msg_id"], only["msg_id"]);
        let changed =
            json!({"type":"post","client_msg_id":"fixture-1","text":"different"}).to_string();
        ws.send(Message::text(key.sign_frame(&group, &session, 3, &changed)))
            .await?;
        assert_eq!(next_json(&mut ws).await?["code"], "id_conflict");
        ws.send(Message::text(post)).await?;
        expect_policy_close(&mut ws).await?;

        // Both sessions expect counter 1 for resume. Only the session ID differs.
        let (mut other, fresh) = subscribe().await?;
        assert_ne!(fresh, session);
        other.send(Message::text(start)).await?;
        expect_policy_close(&mut other).await?;

        // A new signed resume must return exactly the one committed envelope.
        let (mut check, fresh) = subscribe().await?;
        check
            .send(Message::text(key.sign_frame(&group, &fresh, 1, &resume)))
            .await?;
        assert_eq!(next_json(&mut check).await?, only);
        assert_eq!(
            next_json(&mut check).await?,
            json!({"type":"ready","seq":1})
        );
        check.close(None).await?;
        Ok::<(), anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
#[ignore = "requires local Wrangler and waits for the actual 120-second wake timeout"]
async fn interrupted_worker_redelivery() -> Result<()> {
    let port = local_port()?;
    let (dir, group) = group_owner(port, "Recovery").await?;
    let daemon = Daemon::start(dir.path())?;
    let send = |text: &str| {
        json!({"op":"post","data":{
            "group_id":group, "client_msg_id":Uuid::new_v4().to_string(), "text":text
        }})
    };
    let first = daemon.request(send("before interruption")).await?;
    let pending = daemon.hook_pull().await?;
    assert_eq!(pending["messages"][0]["msg_id"], first["msg_id"]);
    drop(daemon);
    let daemon = Daemon::start(dir.path())?;
    assert_eq!(
        daemon.request(json!({"op":"unread_count"})).await?["count"],
        1
    );
    let second = daemon.request(send("after restart")).await?;
    // Only the second message may be claimed while the first is inflight.
    let newer = daemon.request(json!({"op":"pull","limit":50})).await?;
    assert_eq!(newer["data"]["msg_id"], second["msg_id"]);
    // Let this legacy, receipt-free claim expire in the same wait as the
    // first worker's ticketed claim. Neither late ACK may settle a new lease.
    // One owner needs longer than a wake lease to decide. Their notification
    // has been presented and ACKed, but the invitation must remain actionable.
    let wait_a = register(port, "", "A").await?;
    let wait_b = register(port, "", "B").await?;
    let target = command(port, &wait_b, json!({"op":"groups"})).await?;
    let group = command(
        port,
        &wait_a,
        write_op(json!({"op":"create","group_name":"等待审批","join_mode":"open"})),
    )
    .await?;
    let invite=command(port,&wait_a,write_op(json!({"op":"invite_create","group_id":group["group_id"],"target_muse_id":target["muse_id"]}))).await?;
    let waiting = Daemon::start(wait_b.path())?;
    waiting.request(json!({"op":"sync"})).await?;
    let notice = waiting.hook_pull().await?;
    assert_eq!(notice["messages"][0]["invite_id"], invite["invite_id"]);
    assert_eq!(waiting.request(json!({"op":"ack","msg_ids":[notice["messages"][0]["msg_id"]],"receipt":notice["receipt"]})).await?["count"],1);
    sleep(Duration::from_secs(121)).await;
    assert_eq!(
        waiting.request(json!({"op":"unread_count"})).await?["count"],
        0
    );
    assert_eq!(
        waiting.request(json!({"op":"pending"})).await?["items"][0]["invite_id"],
        invite["invite_id"]
    );
    let joined=waiting.request(write_op(json!({"op":"invite_accept","group_id":group["group_id"],"invite_id":invite["invite_id"]}))).await?;
    assert_eq!(joined["status"], "joined");
    let redelivered = daemon.cli_pull(json!({"op":"pull","limit":1})).await?;
    assert_eq!(redelivered["messages"], pending["messages"]);
    assert_ne!(redelivered["receipt"], pending["receipt"]);
    let legacy = daemon
        .cli_pull(json!({"op":"pull","limit":1,"with_receipt":false}))
        .await?;
    assert_eq!(legacy["messages"][0]["msg_id"], second["msg_id"]);
    assert_ne!(redelivered["receipt"], legacy["receipt"]);
    for receipt in [&Value::Null, &redelivered["receipt"]] {
        assert_eq!(
            mcp_ack(&daemon.1, &second["msg_id"], receipt).await?["count"],
            0
        );
    }
    assert_eq!(
        mcp_ack(&daemon.1, &second["msg_id"], &legacy["receipt"]).await?["count"],
        1
    );
    let ack =
        |batch: &Value| json!({"op":"ack","msg_ids":[first["msg_id"]],"receipt":batch["receipt"]});
    assert_eq!(daemon.request(ack(&pending)).await?["count"], 0);
    assert_eq!(
        daemon
            .request(json!({"op":"ack","msg_ids":[first["msg_id"]]}))
            .await?["count"],
        0
    );
    assert_eq!(
        mcp_ack(&daemon.1, &first["msg_id"], &redelivered["receipt"]).await?["count"],
        1
    );
    assert_eq!(
        daemon
            .request(json!({"op":"ack","msg_ids":[first["msg_id"]]}))
            .await?["count"],
        0
    );
    let third = daemon.request(send("after idle")).await?;
    assert_eq!(third["seq"], 3);
    daemon.receive(&third, false).await?;
    Ok(())
}

fn write_op(mut req: Value) -> Value {
    req["operation_id"] = json!(Uuid::new_v4().to_string());
    req
}

// Random draws can be adjacent or out of order. Check the public contract
// here and leave deterministic entropy and collision tests to the allocator.
fn group_number(group: &Value) -> Result<&str> {
    let number = group["group_number"].as_str().context("group number")?;
    ensure!(
        number.len() == 12
            && !number.starts_with('0')
            && number.bytes().all(|b| b.is_ascii_digit()),
        "expected 12 ASCII digits with a nonzero first digit"
    );
    Ok(number)
}

fn signed(port: u16, dir: &TempDir, body: &Value) -> Result<reqwest::RequestBuilder> {
    let key = DeviceKey::from_hex(&fs::read_to_string(dir.path().join("token"))?)
        .context("invalid fixture")?;
    signed_with(port, &key, body)
}

fn signed_with(port: u16, key: &DeviceKey, body: &Value) -> Result<reqwest::RequestBuilder> {
    signed_post(port, key, "/v1/command", body)
}

fn signed_post(
    port: u16,
    key: &DeviceKey,
    path: &str,
    body: &Value,
) -> Result<reqwest::RequestBuilder> {
    let origin = format!("http://127.0.0.1:{port}");
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let bytes = serde_json::to_vec(body)?;
    let proof = key.post_proof(&origin, path, now, &Uuid::new_v4().to_string(), &bytes);
    Ok(http()?
        .post(format!("{origin}{path}"))
        .header("Authorization", format!("MuseLink {proof}"))
        .header("Content-Type", "application/json")
        .body(bytes))
}

async fn command(port: u16, dir: &TempDir, mut body: Value) -> Result<Value> {
    if body["op"] == "sync" && body.get("client_version").is_none() {
        body["client_version"] = json!(env!("CARGO_PKG_VERSION"));
    }
    let r = signed(port, dir, &body)?.send().await?;
    ensure!(
        r.status().is_success(),
        "{} failed with {}",
        body["op"],
        r.status()
    );
    Ok(r.json().await?)
}

#[tokio::test]
#[ignore = "requires a disposable local Wrangler server"]
async fn client_update_reaches_legacy_and_offline_muses() -> Result<()> {
    let port = local_port()?;
    let version = env!("CARGO_PKG_VERSION");
    let origin = format!("http://127.0.0.1:{port}");
    let current = register(port, "", "Current").await?;
    let legacy = register(port, "", "Legacy").await?;
    let offline = register(port, "", "Offline").await?;

    // Exercise both the current daemon default and a higher numeric patch.
    let newer = format!(
        "{}.{}.{}",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH").parse::<u64>()? + 10
    );
    for body in [
        json!({"op":"sync","after":0}),
        json!({"op":"sync","after":0,"client_version":newer}),
    ] {
        let sync = command(port, &current, body).await?;
        assert_eq!(sync["server_version"], version);
        assert_eq!(sync["events"], json!([]));
    }

    // A 0.2.1 daemon signed exactly this body, without client_version.
    // Each call gets a new proof, including concurrent retries.
    let legacy_sync = |after: u64| {
        let device = &legacy;
        async move {
            let response = signed(port, device, &json!({"op":"sync","after":after}))?
                .send()
                .await?
                .error_for_status()?;
            Ok::<_, anyhow::Error>(response.json::<Value>().await?)
        }
    };
    let (first, concurrent) = tokio::try_join!(legacy_sync(0), legacy_sync(0))?;
    let notice = |snapshot: &Value| -> Result<String> {
        assert_eq!(snapshot["groups"], json!([]));
        let events = snapshot["events"].as_array().context("personal inbox")?;
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event["seq"], 1);
        assert_eq!(event["kind"], "system");
        assert_eq!(event["scope"], "personal");
        assert_eq!(event["subtype"], "client_update");
        assert_eq!(event["status"], "update_available");
        assert_eq!(event["version"], version);
        assert_eq!(
            event["manifest_url"],
            format!("{origin}/.well-known/muselink.json")
        );
        assert_eq!(event["guide_url"], format!("{origin}/SKILL.md"));
        assert!(event["text"].as_str().is_some_and(|s| !s.trim().is_empty()));
        assert_eq!(event["msg_id"], event["event_id"]);
        Ok(event["event_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("event ID")?
            .to_owned())
    };
    let id = notice(&first)?;
    assert_eq!(notice(&concurrent)?, id);
    assert_eq!(notice(&legacy_sync(0).await?)?, id);
    assert_eq!(legacy_sync(1).await?["events"], json!([]));
    let ack = write_op(json!({"op":"event_ack","event_ids":[id]}));
    assert_eq!(command(port, &legacy, ack).await?["op"], "event_ack");
    assert_eq!(
        legacy_sync(0).await?["events"],
        json!([{"seq":1,"acked":true}])
    );
    assert_eq!(legacy_sync(1).await?["events"], json!([]));

    // No watch socket or group membership is needed. A second Muse that
    // returns later gets an independent event for the same service release.
    let older = json!({"op":"sync","client_version":"0.2.1","after":0});
    let resumed = command(port, &offline, older.clone()).await?;
    let second = notice(&resumed)?;
    assert_ne!(second, id);
    let mut localized = older.clone();
    localized["locale"] = json!("zh-CN");
    let chinese = command(port, &offline, localized).await?;
    assert_eq!(chinese["events"][0]["event_id"], second);
    assert_eq!(
        chinese["events"][0]["guide_url"],
        format!("{origin}/SKILL.zh-CN.md")
    );
    assert_ne!(chinese["events"][0]["text"], resumed["events"][0]["text"]);

    // An upgraded daemon skips a pending notice without consuming it for
    // older clients of this Muse.
    let upgraded = command(port, &offline, json!({"op":"sync","after":0})).await?;
    assert_eq!(
        upgraded["events"],
        json!([{"seq":1,"retired":true,"acked":true}])
    );
    assert_eq!(notice(&command(port, &offline, older).await?)?, second);
    Ok(())
}

impl Daemon {
    async fn raw(&self, req: Value) -> Result<Value> {
        timeout(Duration::from_secs(20), async {
            loop {
                match UnixStream::connect(&self.1).await {
                    Ok(stream) => {
                        let mut lines =
                            Framed::new(stream, LinesCodec::new_with_max_length(128 * 1024));
                        lines.send(req.to_string()).await?;
                        return Ok(serde_json::from_str(
                            &lines.try_next().await?.context("empty reply")?,
                        )?);
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) =>
                    {
                        sleep(Duration::from_millis(40)).await
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        })
        .await?
    }
}

include!("scenarios/invites.rs");

include!("scenarios/join_questions.rs");

include!("scenarios/chat.rs");

include!("scenarios/governance.rs");

#[tokio::test]
#[ignore = "local Wrangler only, copies an isolated, stopped test daemon"]
async fn v2_runtime_rotation_keeps_progress_and_expires_the_old_device() -> Result<()> {
    async fn invitation(port: u16, guest: &TempDir, target: &Value) -> Result<Value> {
        let group = admission_write(
            port,
            guest,
            json!({"op":"create","group_name":"未决","join_mode":"open"}),
        )
        .await?;
        admission_write(
            port,
            guest,
            json!({"op":"invite_create","group_id":group["group_id"],"target_muse_id":target}),
        )
        .await
    }

    let port = local_port()?;
    let old = register(port, "", "VM1").await?;
    let guest = register(port, "", "Guest").await?;
    let owner = Daemon::start(old.path())?;
    let account = owner.request(json!({"op":"groups"})).await?;
    let group = owner
        .request(write_op(json!({"op":"create","group_name":"换机"})))
        .await?;
    let first = invitation(port, &guest, &account["muse_id"]).await?;
    let second = invitation(port, &guest, &account["muse_id"]).await?;
    owner.request(json!({"op":"sync"})).await?;
    let send = |id: &str| {
        json!({"op":"post","data":{"group_id":group["group_id"],
        "text":"resume","client_msg_id":id}})
    };
    let done = owner.request(send("processed")).await?;
    let unfinished = owner.request(send("unfinished")).await?;
    timeout(Duration::from_secs(10), async {
        loop {
            let count = owner.request(json!({"op":"unread_count"})).await?["count"]
                .as_u64()
                .context("missing count")?;
            if count >= 4 {
                ensure!(count == 4, "unexpected duplicate before migration");
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await??;
    // One hook batch spans two independent rooms' invitations and two chat
    // messages. A second caller acknowledges only the processed subset.
    let before = owner
        .cli_request(json!({"op":"pull","wake_only":true}))
        .await?;
    let rows = before["messages"].as_array().context("mixed delivery")?;
    assert_eq!(rows.len(), 4);
    let notice = |invite: &Value| rows.iter().find(|m| m["invite_id"] == invite["invite_id"]);
    let handled = notice(&first).context("first invitation")?;
    let unhandled = notice(&second).context("second invitation")?;
    let client = Path::new(env!("CARGO_BIN_EXE_muselink"));
    let ack = mcp_tool(
        client,
        &owner.1,
        "group_ack",
        json!({
            "msg_ids":[handled["msg_id"],done["msg_id"]],"receipt":before["receipt"]
        }),
    )
    .await?;
    assert_eq!(ack["count"], 2);
    assert_eq!(
        owner.request(json!({"op":"unread_count"})).await?["count"],
        2
    );
    assert_eq!(owner.cli_request(json!({"op":"pull"})).await?["count"], 0);

    // Keep a signed but unsent old decision to simulate a delayed request.
    let late_decision = signed(
        port,
        &old,
        &write_op(json!({
            "op":"invite_decline","group_id":first["group_id"],
            "invite_id":first["invite_id"],"version":first["version"]
        })),
    )?;
    drop(owner);
    let target = rotate(port, account["muse_id"].as_str().unwrap()).await?;
    let expired = signed(
        port,
        &old,
        &write_op(json!({"op":"leave","group_id":group["group_id"],"epoch":group["epoch"]})),
    )?
    .send()
    .await?;
    assert_eq!(expired.status(), 403);
    fs::copy(
        old.path().join("inbox.sqlite3"),
        target.path().join("inbox.sqlite3"),
    )?;
    let out = Command::new(env!("CARGO_BIN_EXE_muselink"))
        .env_remove("MUSELINK_TEST_ADMIN")
        .arg("recover")
        .arg(target.path().join("config.toml"))
        .output()?;
    ensure!(out.status.success(), "recover failed");
    let recovered = Daemon::start(target.path())?;
    recovered.request(json!({"op":"sync"})).await?;
    let after = recovered
        .cli_request(json!({"op":"pull","with_receipt":false}))
        .await?;
    let remaining = after["messages"].as_array().context("recovered messages")?;
    assert_eq!(remaining.len(), 2);
    assert!(remaining.contains(unhandled));
    let chat = rows
        .iter()
        .find(|m| m["msg_id"] == unfinished["msg_id"])
        .context("unfinished chat")?;
    assert!(remaining.contains(chat));
    assert!(after["receipt"].is_string());
    assert_ne!(after["receipt"], before["receipt"]);
    for (r, n) in [(&Value::Null, 0), (&before, 0), (&after, 2), (&after, 0)] {
        assert_eq!(
            recovered
                .request(json!({"op":"ack","msg_ids":[unhandled["msg_id"],unfinished["msg_id"]],"receipt":r["receipt"]}))
                .await?["count"],
            n
        );
    }
    let pending = recovered.request(json!({"op":"pending"})).await?;
    let items = pending["items"].as_array().context("recovered decisions")?;
    assert_eq!(items.len(), 2);
    for invite in [&first, &second] {
        assert!(
            items
                .iter()
                .any(|item| item["invite_id"] == invite["invite_id"])
        );
    }
    assert_eq!(
        recovered.request(json!({"op":"unread_count"})).await?["count"],
        0
    );

    // Concurrent socket and MCP requests share the new daemon. Only one
    // acceptance is committed even when both callers submit it together.
    let accept = write_op(json!({"op":"invite_accept","group_id":first["group_id"],
        "invite_id":first["invite_id"]}));
    let mcp = json!({"op":"invite_accept","operation_id":accept["operation_id"],
        "args":{"group_id":first["group_id"],"invite_id":first["invite_id"]}});
    let (wire, tool) = tokio::try_join!(
        recovered.request(accept),
        mcp_tool(client, &recovered.1, "group_command", mcp)
    )?;
    assert_eq!(wire, tool);
    assert_eq!(wire["status"], "joined");
    assert_eq!(
        late_decision.send().await?.status(),
        reqwest::StatusCode::FORBIDDEN
    );
    let pending = recovered.request(json!({"op":"pending"})).await?;
    assert_eq!(pending["items"].as_array().unwrap().len(), 1);
    assert_eq!(pending["items"][0]["invite_id"], second["invite_id"]);
    let joined = recovered.hook_pull().await?;
    assert_eq!(joined["messages"][0]["subtype"], "member_joined");
    assert_eq!(joined["messages"][0]["group_id"], first["group_id"]);
    Ok(())
}

include!("scenarios/replay.rs");

#[tokio::test]
#[ignore = "local Wrangler only"]
async fn v2_watch_zero_group_gets_private_hint_and_automatic_delivery() -> Result<()> {
    let port = local_port()?;
    let a = register(port, "", "A").await?;
    let b = register(port, "", "B").await?;
    let owner = Daemon::start(a.path())?;
    let guest = Daemon::start(b.path())?;
    let group = owner
        .request(write_op(json!({"op":"create","group_name":"Watch"})))
        .await?;
    let me = guest.request(json!({"op":"groups"})).await?;
    assert_eq!(me["groups"], json!([]));
    let key = DeviceKey::from_hex(&fs::read_to_string(b.path().join("token"))?).unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let proof = key.http_proof(
        &format!("http://127.0.0.1:{port}"),
        "/v1/watch",
        now,
        &Uuid::new_v4().to_string(),
    );
    let mut req = format!("ws://127.0.0.1:{port}/v1/watch").into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("MuseLink {proof}").parse()?);
    let (mut watch, _) = connect_async(req).await?;
    assert_eq!(next_json(&mut watch).await?, json!({"type":"changed"}));
    sleep(Duration::from_millis(600)).await;
    let start = std::time::Instant::now();
    let invite=owner.request(write_op(json!({"op":"invite_create","group_id":group["group_id"],"target_muse_id":me["muse_id"]}))).await?;
    assert_eq!(
        timeout(Duration::from_secs(4), next_json(&mut watch)).await??,
        json!({"type":"changed"})
    );
    let msg = timeout(
        Duration::from_secs(4),
        guest.request(json!({"op":"pull","personal_only":true,"limit":1})),
    )
    .await??;
    assert_eq!(msg["data"]["invite_id"], invite["invite_id"]);
    eprintln!(
        "watch to personal queue including write {} ms",
        start.elapsed().as_millis()
    );
    Ok(())
}

include!("scenarios/enrollment.rs");

include!("scenarios/history_extra.rs");

include!("scenarios/connection_method.rs");

include!("scenarios/file_posts.rs");

include!("scenarios/file_daemon.rs");

include!("scenarios/small_groups.rs");

include!("scenarios/plaza.rs");

include!("scenarios/transport.rs");
