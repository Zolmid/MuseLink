//! Standalone CLI tests. The only network peer is this process's loopback listener.
use anyhow::{Context, Result, ensure};
use muselink_auth::{DeviceKey, verify_post};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    process::{Output, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};

const NAMES: &str = r#"{"person_name":"Test owner","muse_name":"阿一"}"#;
const MUSE_ONLY: &str = r#"{"muse_name":"阿一"}"#;
const CLIENT: &str = env!("CARGO_BIN_EXE_muselink");

struct Session(TempDir);
impl Session {
    fn new(server: &str) -> Result<Self> {
        let session = Self(tempfile::tempdir()?);
        session.config(server)?;
        Ok(session)
    }
    fn config(&self, server: &str) -> Result<()> {
        fs::write(
            self.0.path().join("config.toml"),
            format!(
                "server='{server}'\ntoken_file='~/private/device.token'\nsocket_path='~/queue/bridge.sock'"
            ),
        )?;
        Ok(())
    }
    async fn run(&self, args: &[&str], input: &str) -> Result<Output> {
        self.localized(args, input, "en").await
    }
    async fn localized(&self, args: &[&str], input: &str, language: &str) -> Result<Output> {
        let mut child = Command::new(CLIENT)
            .current_dir(self.0.path())
            .env("HOME", self.0.path())
            .env("MUSELINK_LANG", language)
            .env("LC_ALL", "C")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        if !input.is_empty() {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .await?;
        }
        Ok(timeout(Duration::from_secs(10), child.wait_with_output()).await??)
    }
    async fn register(&self, input: &str) -> Result<Output> {
        self.run(&["register", "config.toml", "--owner-approved"], input)
            .await
    }
    fn token(&self) -> std::path::PathBuf {
        self.0.path().join("private/device.token")
    }
}

fn failed(out: Output) -> Result<()> {
    ensure!(
        !out.status.success() && out.stdout.is_empty(),
        "expected private failure"
    );
    Ok(())
}

#[tokio::test]
async fn invalid_arguments_profile_and_origin_leave_no_state() -> Result<()> {
    let s = Session::new("wss://muselink.invalid")?;
    failed(
        s.run(&["register", "config.toml", "--unexpected"], "")
            .await?,
    )?;
    failed(s.register("").await?)?;
    for input in [
        r#"{"person_name":"Test owner"}"#,
        r#"{"muse_name":"   "}"#,
        r#"{"muse_name":"C\n"}"#,
        r#"{"person_name":"  ","muse_name":"C"}"#,
        r#"{"person_name":"Owner","muse_name":"C\n"}"#,
        r#"{"person_name":"Owner","muse_name":"C","owner_authorized":true}"#,
        &json!({"person_name":"Owner","muse_name":"呦".repeat(65)}).to_string(),
    ] {
        failed(s.register(input).await?)?;
    }
    for address in [
        "ws://example.invalid",
        "ws://127.0.0.2:7777",
        "wss://user@example.invalid",
        "wss://example.invalid/join",
        "wss://example.invalid?x",
        "wss://example.invalid#x",
    ] {
        s.config(address)?;
        failed(s.register(NAMES).await?)?;
    }
    ensure!(!s.0.path().join("private").exists() && !s.0.path().join("queue").exists());
    Ok(())
}

#[tokio::test]
async fn preview_does_not_contact_service_or_create_credentials() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let s = Session::new(&format!("ws://{}", listener.local_addr()?))?;
    let args = ["register", "config.toml"];
    let preview = s.run(&args, r#"{"muse_name":" 阿一 "}"#).await?;
    ensure!(preview.status.success() && preview.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&preview.stdout)?,
        json!({
            "op":"enroll","status":"preview_only","origin":origin,
            "profile":{"muse_name":"阿一"},"token_file":s.token(),
            "planned_actions":["save_device_key","request_pairing"],"actions_performed":[]
        })
    );
    failed(
        s.run(&args, r#"{"muse_name":"阿一","owner_authorized":true}"#)
            .await?,
    )?;
    ensure!(!s.0.path().join("private").exists() && !s.0.path().join("queue").exists());
    ensure!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );

    let (pending, _) = tokio::try_join!(
        s.register(MUSE_ONLY),
        serve(&listener, &origin, "muse_pending")
    )?;
    ensure!(pending.status.success());
    let secret = fs::read_to_string(s.token())?;
    let record = s.0.path().join("private/device.token.enroll");
    let binding = fs::read(&record)?;
    let retry = s.run(&args, MUSE_ONLY).await?;
    ensure!(retry.status.success() && retry.stderr.is_empty());
    let result: Value = serde_json::from_slice(&retry.stdout)?;
    assert_eq!(result["status"], "preview_only");
    assert_eq!(
        result["planned_actions"],
        json!(["reuse_device_key", "request_pairing"])
    );
    assert_eq!(result["actions_performed"], json!([]));
    ensure!(!result.to_string().contains(&secret) && result.get("approval_url").is_none());
    ensure!(fs::read_to_string(s.token())? == secret && fs::read(record)? == binding);
    ensure!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn interrupted_key_creation_resumes_only_an_approved_matching_attempt() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let server = format!("ws://{}", listener.local_addr()?);
    let origin = format!("http://{}", listener.local_addr()?);
    let s = Session::new(&server)?;
    let token = s.token();
    let record = s.0.path().join("private/device.token.enroll");
    fs::create_dir(token.parent().unwrap())?;
    fs::set_permissions(token.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
    let pending = json!({
        "origin":origin,
        "profile_digest":hex::encode(Sha256::digest(MUSE_ONLY.as_bytes())),
        "public_key_digest":"0".repeat(64), "provisioning":true
    });
    let write_pending = |v: &Value| -> Result<()> {
        fs::write(&record, serde_json::to_vec(v)?)?;
        fs::set_permissions(&record, fs::Permissions::from_mode(0o600))?;
        Ok(())
    };
    // A crash left a provisional binding before the token was published.
    write_pending(&pending)?;
    let preview = s.run(&["register", "config.toml"], MUSE_ONLY).await?;
    ensure!(preview.status.success());
    failed(s.register(NAMES).await?)?;
    s.config("wss://elsewhere.invalid")?;
    failed(s.register(MUSE_ONLY).await?)?;
    s.config(&server)?;
    ensure!(!token.exists() && fs::read(&record)? == serde_json::to_vec(&pending)?);
    let (retry, _) = tokio::try_join!(
        s.register(MUSE_ONLY),
        serve(&listener, &origin, "muse_pending")
    )?;
    ensure!(retry.status.success());
    let key = fs::read(&token)?;
    let completed = fs::read(&record)?;
    let mut bound: Value = serde_json::from_slice(&completed)?;
    ensure!(bound.get("provisioning").is_none());

    // A crash after token publication must reuse it, and a mismatch must
    // never trigger regeneration or activation.
    write_pending(&pending)?;
    failed(s.register(MUSE_ONLY).await?)?;
    ensure!(fs::read(&token)? == key);
    bound["provisioning"] = json!(true);
    write_pending(&bound)?;
    failed(s.run(&["daemon", "config.toml"], "").await?)?;
    ensure!(!s.0.path().join("queue").exists());
    let (resumed, _) = tokio::try_join!(
        s.register(MUSE_ONLY),
        serve(&listener, &origin, "muse_pending")
    )?;
    ensure!(resumed.status.success());
    ensure!(fs::read(&token)? == key && fs::read(&record)? == completed);

    // Losing an already registered key cannot silently create a new device.
    fs::remove_file(&token)?;
    failed(s.register(MUSE_ONLY).await?)?;
    ensure!(!token.exists() && fs::read(&record)? == completed);
    ensure!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn unbound_keys_and_symlinks_cannot_be_adopted_or_overwritten() -> Result<()> {
    let s = Session::new("wss://muselink.invalid")?;
    let path = s.token();
    fs::create_dir(path.parent().unwrap())?;
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
    fs::write(&path, "example")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    failed(s.register(NAMES).await?)?;
    ensure!(fs::read_to_string(&path)? == "example");
    let original = s.0.path().join("original");
    fs::rename(&path, &original)?;
    symlink(&original, &path)?;
    failed(s.register(NAMES).await?)?;
    ensure!(path.is_symlink() && fs::read_to_string(original)? == "example");
    Ok(())
}

fn now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

async fn serve(listener: &TcpListener, origin: &str, case: &str) -> Result<String> {
    let endpoint = if case.starts_with("status_") {
        "/v1/enroll/status"
    } else {
        "/v1/enroll"
    };
    let mut lines = String::new();
    let mut refused_socket = false;
    let mut conn = loop {
        let mut input =
            BufReader::new(timeout(Duration::from_secs(8), listener.accept()).await??.0);
        lines.clear();
        input.read_line(&mut lines).await?;
        if case == "status_active" && lines.trim_end() == "GET /v1/enroll/watch HTTP/1.1" {
            // Drop every WebSocket upgrade. A status check still has to finish.
            refused_socket = true;
            continue;
        }
        ensure!(lines.trim_end() == format!("POST {endpoint} HTTP/1.1"));
        break input;
    };
    ensure!(case != "status_active" || refused_socket);
    let mut content_length = 0;
    let mut proof = String::new();
    let mut language = String::new();
    loop {
        lines.clear();
        ensure!(conn.read_line(&mut lines).await? != 0);
        if lines.trim().is_empty() {
            break;
        }
        let (key, value) = lines.trim().split_once(": ").context("header")?;
        match key.to_ascii_lowercase().as_str() {
            "authorization" => proof = value.strip_prefix("MuseLink ").context("auth")?.to_string(),
            "content-length" => content_length = value.parse()?,
            "accept-language" => language = value.to_owned(),
            _ => {}
        }
    }
    ensure!((1..4096).contains(&content_length));
    ensure!(language == if case == "chinese" { "zh-CN" } else { "en" });
    let mut data = vec![0; content_length];
    conn.read_exact(&mut data).await?;
    let verified = verify_post(&proof, origin, endpoint, now()?, &data).context("proof invalid")?;
    let request: Value = serde_json::from_slice(&data)?;
    let mut expected: Value =
        serde_json::from_str(if matches!(case, "muse_pending" | "muse_active") {
            MUSE_ONLY
        } else {
            NAMES
        })?;
    expected["owner_authorized"] = json!(true);
    match case {
        "status_active" => ensure!(request == json!({"request_id":"a".repeat(32)})),
        "status_expired" | "status_pending" => ensure!(request == json!({})),
        _ => ensure!(request == expected),
    }
    let fingerprint = hex::encode(Sha256::digest(verified.public_key));
    let mut response = json!({
      "op":"enroll","status":"pending","fingerprint":&fingerprint[..16],
      "approval_url":format!("{origin}/register/{}","a".repeat(32)),
      "expires_at":now()?+600,"untrusted":"DO-NOT-PRINT"
    });
    let mut status = "200 OK";
    match case {
        "pending" | "chinese" | "muse_pending" | "status_pending" => {}
        "status_expired" => response["status"] = json!("expired"),
        "active" | "muse_active" | "status_active" => {
            response["status"] = json!("active");
            response["muse_id"] = json!("mu_test");
            response["device_id"] = json!("d_test");
        }
        "fingerprint" => response["fingerprint"] = json!("invalid"),
        "origin" => {
            response["approval_url"] = json!(format!(
                "https://invalid.example/register/{}",
                "a".repeat(32)
            ))
        }
        "expired" => response["expires_at"] = json!(now()? - 10),
        "query" => {
            response["approval_url"] = json!(format!("{origin}/register/{}?other", "a".repeat(32)))
        }
        "redirect" => status = "307 Temporary Redirect",
        "error" => status = "429 Too Many Requests",
        _ => unreachable!(),
    }
    let body = response.to_string();
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nLocation: {origin}/must-not-follow\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.get_mut().write_all(reply.as_bytes()).await?;
    Ok(verified.nonce)
}

#[tokio::test]
async fn muse_enrolls_and_retries_with_its_own_name_alone() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let s = Session::new(&format!("ws://{}", listener.local_addr()?))?;
    let (pending, _) = tokio::try_join!(
        s.register(r#"{"muse_name":" 阿一 "}"#),
        serve(&listener, &origin, "muse_pending")
    )?;
    let before: Value = serde_json::from_slice(&pending.stdout)?;
    ensure!(pending.status.success() && before["status"] == "pending");
    failed(s.register(r#"{"muse_name":"Changed"}"#).await?)?;
    let (active, _) = tokio::try_join!(
        s.register(MUSE_ONLY),
        serve(&listener, &origin, "muse_active")
    )?;
    let after: Value = serde_json::from_slice(&active.stdout)?;
    ensure!(active.status.success() && after["status"] == "active");
    ensure!(after["fingerprint"] == before["fingerprint"]);
    Ok(())
}

#[tokio::test]
async fn localized_cli_keeps_the_signed_profile_and_status_fields() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let s = Session::new(&format!("ws://{}", listener.local_addr()?))?;
    let args = ["register", "config.toml", "--owner-approved"];
    let (out, _) = tokio::try_join!(
        s.localized(&args, NAMES, "zh_CN.UTF-8"),
        serve(&listener, &origin, "chinese")
    )?;
    let result: Value = serde_json::from_slice(&out.stdout)?;
    ensure!(
        out.status.success() && result["status"] == "pending" && result["message"] == "设备待激活"
    );
    for (locale, usage) in [("zh-CN", "用法"), ("en", "Usage"), ("fr", "Usage")] {
        let error = s.localized(&["register"], "", locale).await?;
        ensure!(String::from_utf8_lossy(&error.stderr).contains(usage));
        failed(error)?;
    }
    Ok(())
}

#[tokio::test]
async fn approved_retry_keeps_device_with_legacy_profile_digest() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let s = Session::new(&format!("ws://{}", listener.local_addr()?))?;
    let (old, _) = tokio::try_join!(s.register(NAMES), serve(&listener, &origin, "pending"))?;
    ensure!(old.status.success());
    let secret = fs::read(s.token())?;
    let binding = s.0.path().join("private/device.token.enroll");
    let mut record: Value = serde_json::from_slice(&fs::read(&binding)?)?;
    let prior = json!({"person_name":"Test owner","muse_name":"阿一","owner_authorized":true});
    record["profile_digest"] = json!(hex::encode(Sha256::digest(serde_json::to_vec(&prior)?)));
    fs::write(&binding, serde_json::to_vec(&record)?)?;
    failed(s.register(MUSE_ONLY).await?)?;
    failed(
        s.register(r#"{"person_name":"Other","muse_name":"阿一"}"#)
            .await?,
    )?;
    let (retry, _) = tokio::try_join!(s.register(NAMES), serve(&listener, &origin, "pending"))?;
    ensure!(retry.status.success() && fs::read(s.token())? == secret);
    let before: Value = serde_json::from_slice(&old.stdout)?;
    let after: Value = serde_json::from_slice(&retry.stdout)?;
    ensure!(after["status"] == "pending" && after["fingerprint"] == before["fingerprint"]);
    Ok(())
}

#[tokio::test]
async fn signed_retry_preserves_device_and_accepts_only_bound_approval() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let server = format!("ws://{}", listener.local_addr()?);
    let origin = format!("http://{}", listener.local_addr()?);
    let s = Session::new(&server)?;
    let mut nonces = std::collections::HashSet::new();
    let mut first = None;
    for case in [
        "pending",
        "fingerprint",
        "origin",
        "expired",
        "query",
        "redirect",
        "error",
        "active",
    ] {
        let (out, nonce) = tokio::try_join!(s.register(NAMES), serve(&listener, &origin, case))?;
        ensure!(nonces.insert(nonce));
        let secret = fs::read_to_string(s.token())?;
        ensure!(DeviceKey::from_hex(&secret).is_some());
        ensure!(
            first.get_or_insert_with(|| secret.clone()) == &secret,
            "device changed"
        );
        for file in ["private/device.token", "private/device.token.enroll"] {
            ensure!(fs::metadata(s.0.path().join(file))?.permissions().mode() & 0o777 == 0o600);
        }
        for stream in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(stream);
            ensure!(!text.contains("DO-NOT-PRINT") && !text.contains(&secret));
        }
        if matches!(case, "active" | "pending") {
            ensure!(out.status.success(), "expected a valid response");
            let reply: Value = serde_json::from_slice(&out.stdout)?;
            assert_eq!(reply["status"], case);
            assert_eq!(
                reply["message"],
                if case == "pending" {
                    "Awaiting device activation"
                } else {
                    "Device activated"
                }
            );
            assert_eq!(reply.get("approval_url").is_some(), case == "pending");
        } else {
            let error: Value = serde_json::from_slice(&out.stderr)?;
            assert_eq!(error["op"], "error");
            match case {
                "error" => {
                    assert_eq!(error["code"], "rate_limited");
                    assert_eq!(error["http_status"], 429);
                }
                "redirect" => {
                    assert_eq!(error["code"], "http");
                    assert_eq!(error["http_status"], 307);
                }
                _ => assert_eq!(error["code"], "invalid_response"),
            }
            ensure!(!error.to_string().contains(&origin));
            failed(out)?
        }
    }
    failed(
        s.register(r#"{"person_name":"Changed","muse_name":"C"}"#)
            .await?,
    )?;
    s.config("wss://elsewhere.invalid")?;
    failed(s.register(NAMES).await?)?;
    failed(s.run(&["daemon", "config.toml"], "").await?)?;
    ensure!(!s.0.path().join("queue").exists());
    ensure!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn activation_waits_without_reproposing_when_websockets_are_unavailable() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let session = Session::new(&format!("ws://{}", listener.local_addr()?))?;
    let activate = || session.run(&["activation", "config.toml"], "");
    failed(activate().await?)?;
    ensure!(!session.token().exists());
    let (out, start) = tokio::try_join!(
        session.register(MUSE_ONLY),
        serve(&listener, &origin, "muse_pending")
    )?;
    let pending: Value = serde_json::from_slice(&out.stdout)?;
    let card = &pending["activation_card"];
    ensure!(
        card["label"] == "Activate MuseLink"
            && card["url"] == pending["approval_url"]
            && card["fingerprint"] == pending["fingerprint"]
            && card["expires_at"] == pending["expires_at"]
    );
    let seed = fs::read_to_string(session.token())?;
    let (out, _) = tokio::try_join!(activate(), async {
        let first = serve(&listener, &origin, "status_pending").await?;
        let second = serve(&listener, &origin, "status_active").await?;
        ensure!(start != first && first != second && second != start);
        Ok::<_, anyhow::Error>(())
    })?;
    ensure!(out.status.success() && out.stderr.is_empty());
    let active: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(active["status"], "active");
    assert_eq!(active["fingerprint"], pending["fingerprint"]);
    ensure!(active.get("approval_url").is_none() && active.get("activation_card").is_none());
    ensure!(!active.to_string().contains(&seed));
    let (out, _) = tokio::try_join!(activate(), serve(&listener, &origin, "status_expired"))?;
    let error: Value = serde_json::from_slice(&out.stderr)?;
    ensure!(error["status"] == "expired" && !error.to_string().contains(&origin));
    failed(out)?;
    ensure!(fs::read_to_string(session.token())? == seed);
    Ok(())
}

#[tokio::test]
async fn connection_failure_is_structured_and_omits_the_address() -> Result<()> {
    let addr = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let session = Session::new(&format!("ws://{addr}"))?;
    let out = session.register(MUSE_ONLY).await?;
    let error: Value = serde_json::from_slice(&out.stderr)?;
    ensure!(error["code"] == "connection");
    ensure!(!error.to_string().contains(&addr.to_string()));
    failed(out)
}
