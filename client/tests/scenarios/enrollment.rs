mod enrollment {
    use super::*;
    use tokio::io::AsyncWriteExt;

    const OWNER: &str = "Owner & user";
    const MUSE: &str = "Muse <test>";

    const TOKEN: &str = ".config/muselink/device.token";
    const CONFIG: &str = ".config/muselink/config.toml";
    const SOCKET: &str = ".local/share/muselink/custom socket.sock";
    const CLIENT: &str = ".local/bin/muselink";

    // Only the VM scheduler and its terminal wake/silent functions are stand-ins.
    // Run the actual release hook with the real request CLI and daemon.
    fn prepare_home(dir: &Path, port: u16) -> Result<()> {
        let template = include_str!("../../../bootstrap/templates/daemon.toml");
        let daemon = template.replace("{{websocket}}", &format!("ws://127.0.0.1:{port}"));
        let hook = include_str!("../../../bootstrap/templates/hook.sh");
        let mut executable = PathBuf::from(env!("CARGO_BIN_EXE_muselink"));
        if let Some(path) = env::var_os("MUSELINK_TEST_PREVIEW") {
            let preview: Value = serde_json::from_slice(&fs::read(path)?)?;
            ensure!(
                preview["mode"] == "demo"
                    && preview["status"] == "preview_only"
                    && preview["origin"] == format!("http://127.0.0.1:{port}")
                    && preview["actions_performed"] == json!([])
                    && preview["websocket"] == format!("ws://127.0.0.1:{port}")
                    && preview["verified_files"].as_array().is_some_and(|files| {
                        ["daemon.toml", "hook.sh"]
                            .iter()
                            .all(|name| files.iter().any(|entry| entry["name"] == *name))
                    }),
                "missing verified demo templates or WebSocket endpoint"
            );
            // ci-worker.sh extracts the verified archive only on a matching Linux host.
            if let Some(binary) = env::var_os("MUSELINK_TEST_PACKAGED_CLIENT") {
                executable = binary.into();
            }
        }
        for relative in [".local/bin", ".config/muselink", ".local/share/muselink"] {
            let private = dir.join(relative);
            fs::create_dir_all(&private)?;
            fs::set_permissions(private, fs::Permissions::from_mode(0o700))?;
        }
        fs::copy(executable, dir.join(CLIENT))?;
        // Existing VM settings take precedence over default template paths.
        fs::write(
            dir.join(CONFIG),
            daemon.replace("bridge.sock", "custom socket.sock"),
        )?;
        fs::set_permissions(dir.join(CONFIG), fs::Permissions::from_mode(0o600))?;
        fs::write(dir.join("hook.sh"), hook)?;
        fs::write(
            dir.join("runtime.sh"),
            r#"silent() { exit 0; }
wake() { printf '%s\n' "$2"; exit 0; }
"#,
        )?;
        Ok(())
    }

    async fn run_hook(home: &Path) -> Result<Option<Value>> {
        let output = timeout(
            Duration::from_secs(10),
            tokio::process::Command::new("bash")
                .env_clear()
                .env("PATH", env::var_os("PATH").context("missing PATH")?)
                .env("HOME", home)
                .env("HATCH_HOOK_RUNTIME", home.join("runtime.sh"))
                .arg(home.join("hook.sh"))
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            output.status.success() && output.stderr.is_empty(),
            "unexpected hook error"
        );
        if output.stdout.is_empty() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&output.stdout)?))
    }

    async fn register_cli(dir: &TempDir, approved: bool) -> Result<Value> {
        let mut cmd = tokio::process::Command::new(dir.path().join(CLIENT));
        cmd.env_remove("MUSELINK_TEST_ADMIN")
            .env("MUSELINK_LANG", "zh-CN")
            .env("HOME", dir.path())
            .arg("register")
            .arg(dir.path().join(CONFIG));
        if approved {
            cmd.arg("--owner-approved");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let input = json!({"person_name":OWNER,"muse_name":MUSE});
        child
            .stdin
            .take()
            .context("missing CLI stdin")?
            .write_all(format!("{input}\n").as_bytes())
            .await?;
        let out = timeout(Duration::from_secs(20), child.wait_with_output()).await??;
        let path = dir.path().join(TOKEN);
        ensure!(out.status.success(), "enrollment CLI failed");
        if !approved {
            ensure!(!path.exists() && !dir.path().join(format!("{TOKEN}.enroll")).exists());
            return Ok(serde_json::from_slice(&out.stdout)?);
        }
        let seed = fs::read_to_string(path)?;
        for bytes in [&out.stdout, &out.stderr] {
            ensure!(
                !String::from_utf8_lossy(bytes).contains(seed.trim()),
                "CLI disclosed the local device secret"
            );
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn signed_enrollment(
        origin: &str,
        key: &DeviceKey,
        authorized: Option<bool>,
    ) -> Result<reqwest::RequestBuilder> {
        let mut input = json!({"person_name":OWNER,"muse_name":MUSE});
        if let Some(value) = authorized {
            input["owner_authorized"] = json!(value);
        }
        let body = serde_json::to_vec(&input)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let proof = key.post_proof(
            origin,
            "/v1/enroll",
            now,
            &Uuid::new_v4().to_string(),
            &body,
        );
        Ok(http()?
            .post(format!("{origin}/v1/enroll"))
            .header("Authorization", format!("MuseLink {proof}"))
            .header("Content-Type", "application/json")
            .body(body))
    }

    // A failed request must not include the private approval URL in CI logs.
    async fn status(request: reqwest::RequestBuilder) -> Result<reqwest::StatusCode> {
        Ok(request
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .status())
    }

    async fn preview(client: &reqwest::Client, url: &str, fp: &str, seed: &str) -> Result<String> {
        let page = client
            .get(url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(page.status().is_success(), "approval preview unavailable");
        ensure!(
            page.headers()
                .get(reqwest::header::CACHE_CONTROL)
                .is_some_and(|h| h == "private, no-store, no-transform"),
            "approval page must remain private and unmodified"
        );
        let html = page.text().await.map_err(reqwest::Error::without_url)?;
        let lower = html.to_ascii_lowercase();
        ensure!(
            !lower.contains("captcha")
                && !lower.contains("turnstile")
                && !lower.contains("<script"),
            "unexpected human verification challenge"
        );
        ensure!(
            html.contains(fp)
                && html.contains("Owner &amp; user")
                && html.contains("Muse &lt;test&gt;")
                && !html.contains(MUSE)
                && !html.contains(seed.trim()),
            "incorrect approval preview"
        );
        let confirmation = html
            .split_once(r#"<input type="hidden" name="confirmation" value=""#)
            .and_then(|(_, s)| s.split_once('"'))
            .map(|(value, _)| value)
            .context("missing owner confirmation field")?;
        ensure!(
            confirmation.len() == 32
                && confirmation
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "malformed owner confirmation field"
        );
        Ok(confirmation.to_owned())
    }

    #[tokio::test]
    #[ignore = "disposable Wrangler loopback only"]
    async fn public_enrollment_confirms_once_then_creates_first_group() -> Result<()> {
        let port = local_port()?;
        let origin = format!("http://127.0.0.1:{port}");
        let dir = tempfile::tempdir_in("/tmp")?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        prepare_home(dir.path(), port)?;
        let plan = register_cli(&dir, false).await?;
        ensure!(
            plan["status"] == "preview_only"
                && plan["origin"] == origin
                && plan["actions_performed"] == json!([])
                && plan.get("approval_url").is_none()
        );
        let pending = register_cli(&dir, true).await?;
        ensure!(
            pending["op"] == "enroll"
                && pending["status"] == "pending"
                && pending["message"] == "设备待激活",
            "expected pending enrollment"
        );
        let file = dir.path().join(TOKEN);
        ensure!(
            file.metadata()?.permissions().mode() & 0o777 == 0o600,
            "incorrect device file mode"
        );
        let seed = fs::read_to_string(&file)?;
        let key = DeviceKey::from_hex(seed.trim()).context("invalid local key format")?;
        let url = pending["approval_url"]
            .as_str()
            .context("approval URL missing")?;
        let id = url
            .strip_prefix(&format!("{origin}/register/"))
            .context("unexpected approval origin")?;
        let fp = pending["fingerprint"]
            .as_str()
            .context("missing fingerprint")?;
        let hex = |s: &str| {
            s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        };
        ensure!(
            id.len() == 32 && hex(id) && fp.len() == 16 && hex(fp),
            "unexpected enrollment identifiers"
        );
        ensure!(
            pending["expires_at"]
                .as_u64()
                .is_some_and(|t| t > SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()),
            "invalid enrollment expiry"
        );

        let card = &pending["activation_card"];
        ensure!(
            card["label"] == "激活 MuseLink"
                && card["url"] == url
                && card["fingerprint"] == fp
                && card["expires_at"] == pending["expires_at"],
            "activation card differs from the verified proposal"
        );

        // The status route consumes a proof, never the pending proposal.
        let status_path = "/v1/enroll/status";
        let check = signed_post(port, &key, status_path, &json!({"request_id":id}))?;
        let snapshot: Value = check
            .try_clone()
            .context("status proof")?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(snapshot["status"] == "pending" && snapshot["approval_url"] == url);
        ensure!(status(check).await? == reqwest::StatusCode::FORBIDDEN);
        let other: Value = signed_post(
            port,
            &key,
            status_path,
            &json!({"request_id":Uuid::new_v4().simple().to_string()}),
        )?
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
        ensure!(other["status"] == "expired" && other.get("approval_url").is_none());

        for approval in [None, Some(false)] {
            ensure!(
                status(signed_enrollment(&origin, &key, approval)?).await?
                    == reqwest::StatusCode::BAD_REQUEST,
                "enrollment without explicit owner authorization should return HTTP 400"
            );
        }
        let retry = signed_enrollment(&origin, &key, Some(true))?;
        let repeated = retry
            .try_clone()
            .context("cannot clone proof")?
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        ensure!(
            repeated["status"] == "pending"
                && repeated["approval_url"] == url
                && repeated["fingerprint"] == fp
                && repeated["expires_at"] == pending["expires_at"],
            "fresh signature changed the pending enrollment"
        );
        ensure!(
            !status(retry).await?.is_success(),
            "accepted the same signed request twice"
        );
        let client = http()?;
        let confirmation = preview(&client, url, fp, &seed).await?;
        let again = preview(&client, url, fp, &seed).await?;
        ensure!(
            confirmation == again
                && confirmation != id
                && !repeated.to_string().contains(&confirmation),
            "confirmation refreshed on preview or disclosed to enrollment API"
        );
        let submit = |source: &str, consent: &str, check: &str| {
            client
                .post(url)
                .header("Origin", source)
                .form(&[("confirm", consent), ("confirmation", check)])
        };
        for request in [
            submit("https://other.invalid", "yes", &confirmation),
            submit(&origin, "no", &confirmation),
            submit(&origin, "yes", id),
            client
                .post(url)
                .header("Origin", &origin)
                .form(&[("confirm", "yes")]),
        ] {
            ensure!(
                !status(request).await?.is_success(),
                "invalid approval accepted"
            );
        }
        let groups = json!({"op":"groups"});
        ensure!(
            !status(signed_with(port, &key, &groups)?)
                .await?
                .is_success(),
            "unapproved device can authenticate"
        );

        let mut waiter = tokio::process::Command::new(dir.path().join(CLIENT))
            .env_remove("MUSELINK_TEST_ADMIN")
            .env("MUSELINK_LANG", "zh-CN")
            .env("HOME", dir.path())
            .arg("activation")
            .arg(dir.path().join(CONFIG))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        // A second observer verifies the actual push separately from the
        // command's HTTPS fallback. Neither hint contains enrollment data.
        let path = "/v1/enroll/watch";
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let proof = key.http_proof(&origin, path, now, &Uuid::new_v4().to_string());
        let mut request = format!("ws://127.0.0.1:{port}{path}").into_client_request()?;
        let mut auth = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
            "MuseLink {proof}"
        ))?;
        auth.set_sensitive(true);
        request.headers_mut().insert("Authorization", auth);
        let (mut hints, _) = timeout(Duration::from_secs(8), connect_async(request)).await??;
        let changed = json!({"type":"changed"});
        ensure!(timeout(Duration::from_secs(5), next_json(&mut hints)).await?? == changed);
        ensure!(
            waiter.try_wait()?.is_none(),
            "waiter exited before owner approval"
        );
        let approve = || status(submit(&origin, "yes", &confirmation));
        let (a, b) = tokio::try_join!(approve(), approve())?;
        ensure!(
            a.is_success() ^ b.is_success(),
            "expected exactly one successful approval"
        );
        ensure!(!approve().await?.is_success(), "approval replay succeeded");
        ensure!(timeout(Duration::from_secs(5), next_json(&mut hints)).await?? == changed);
        hints.close(None).await?;
        let output = timeout(Duration::from_secs(12), waiter.wait_with_output()).await??;
        ensure!(
            output.status.success() && output.stderr.is_empty(),
            "activation waiter failed"
        );
        let active: Value = serde_json::from_slice(&output.stdout)?;
        // Recovery after a lost hint needs only the device signature and D1 status.
        let resumed: Value = signed_post(port, &key, status_path, &json!({}))?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            resumed["status"] == "active"
                && resumed["muse_id"] == active["muse_id"]
                && resumed["device_id"] == active["device_id"]
                && resumed.get("approval_url").is_none()
        );
        ensure!(register_cli(&dir, true).await? == active);

        ensure!(
            active["op"] == "enroll"
                && active["status"] == "active"
                && active["message"] == "设备已激活"
                && active["fingerprint"] == fp
                && active["device_id"].is_string()
                && active["muse_id"].is_string()
                && active.get("approval_url").is_none()
                && fs::read_to_string(file)? == seed,
            "registration retry changed device identity"
        );
        let home = dir.path();
        let binary = home.join(CLIENT);
        let daemon = Daemon(
            Command::new(&binary)
                .env_remove("MUSELINK_TEST_ADMIN")
                .env("HOME", home)
                .arg("daemon")
                .arg(home.join(CONFIG))
                .spawn()?,
            home.join(SOCKET),
        );
        let me = daemon.request(groups).await?;
        for (locale, message) in [
            ("zh-CN", "limit 必须大于 0"),
            ("en", "limit must be positive"),
        ] {
            let invalid = daemon
                .raw(json!({"op":"pull", "limit":0, "locale":locale}))
                .await?;
            ensure!(invalid["code"] == "invalid_limit" && invalid["message"] == message);
        }
        ensure!(
            me["muse_id"] == active["muse_id"] && me["groups"] == json!([]),
            "expected a new zero-group account"
        );
        let health = http()?
            .get(format!("{origin}/health"))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        let sync = daemon.request(json!({"op":"sync"})).await?;
        for result in [&me, &sync] {
            ensure!(
                result["client_version"] == env!("CARGO_PKG_VERSION")
                    && result["server_version"] == health["version"]
                    && health["version"].is_string()
            );
        }
        ensure!(
            run_hook(home).await?.is_none(),
            "empty inbox woke the worker"
        );
        let inviter = register(port, "", "Peer").await?;
        let offer = command(
            port,
            &inviter,
            write_op(json!({"op":"create","group_name":"Invitations"})),
        )
        .await?;
        let invite = command(port, &inviter, write_op(json!({"op":"invite_create","group_id":offer["group_id"],"target_muse_id":active["muse_id"]}))).await?;
        ensure!(invite["invite_id"].is_string());
        let batch = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(batch) = run_hook(home).await? {
                    return Ok::<_, anyhow::Error>(batch);
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        let event = &batch["messages"][0];
        ensure!(
            batch["count"] == 1
                && batch["receipt"].is_string()
                && event["scope"] == "personal"
                && event["kind"] == "system"
                && event["event_id"].is_string()
                && event["event_id"] == event["msg_id"]
                && event["subtype"] == "group_invite"
                && event["invite_id"] == invite["invite_id"],
            "unexpected zero-group wake batch"
        );
        let template: Value =
            serde_json::from_str(include_str!("../../../bootstrap/templates/mcp.json"))?;
        let config = template["mcpServers"]["muselink"]["env"]["MUSELINK_CONFIG"]
            .as_str()
            .context("MCP must use the daemon configuration")?;
        let tools = |name, args| {
            let mut cmd = tokio::process::Command::new(&binary);
            cmd.env("HOME", home)
                .env("MUSELINK_CONFIG", config)
                // The 0.2.4 updater adds this value even to a new MCP template.
                .env(
                    "MUSELINK_SOCKET",
                    home.join(".local/share/muselink/bridge.sock"),
                );
            mcp_with_env(cmd, name, args)
        };
        let ack = json!({"msg_ids":[event["msg_id"]],"receipt":batch["receipt"]});
        let confirmed = timeout(Duration::from_secs(10), tools("group_ack", ack)).await??;
        ensure!(confirmed["count"] == 1 && run_hook(home).await?.is_none());
        let pending = timeout(
            Duration::from_secs(10),
            tools("group_command", json!({"op":"pending"})),
        )
        .await??;
        ensure!(pending["items"][0]["invite_id"] == invite["invite_id"]);
        // A missing or invalid explicit configuration must not silently select
        // a different live daemon via the inherited socket or home directory.
        fs::write(home.join("invalid.toml"), "socket_path = 'wrong'")?;
        for file in ["~/invalid.toml", "~/missing.toml"] {
            let mut cmd = tokio::process::Command::new(&binary);
            cmd.env("HOME", home)
                .env("MUSELINK_CONFIG", file)
                .env("MUSELINK_SOCKET", &daemon.1);
            ensure!(
                timeout(
                    Duration::from_secs(10),
                    mcp_with_env(cmd, "group_command", json!({"op":"groups"}))
                )
                .await?
                .is_err(),
                "invalid configuration selected another daemon"
            );
        }
        ensure!(
            daemon.request(json!({"op":"groups"})).await?["groups"] == json!([]),
            "handling an invitation changed membership"
        );
        let first = daemon
            .request(write_op(json!({"op":"create","group_name":"First group"})))
            .await?;
        ensure!(
            first["role"] == "owner" && first["owner_muse_id"] == active["muse_id"],
            "first group ownership mismatch"
        );
        // Simulate the operator's separate revocation in the disposable fixture.
        // The production service does not expose the fixture admin UI.
        let (request, form_id, admin) = admin_form(port).await?;
        let revoked = status(request.form(&[
            ("form_id", form_id.as_str()),
            ("admin_token", admin.as_str()),
            ("action", "revoke"),
            (
                "device_id",
                active["device_id"].as_str().context("missing device")?,
            ),
        ]))
        .await?;
        ensure!(revoked.is_success());
        for request in [
            signed_with(port, &key, &json!({"op":"groups"}))?,
            signed_enrollment(&origin, &key, Some(true))?,
            signed_post(port, &key, status_path, &json!({}))?,
        ] {
            ensure!(
                status(request).await? == reqwest::StatusCode::FORBIDDEN,
                "revoked device regained access"
            );
        }
        drop(daemon);
        ensure!(
            run_hook(home).await?.is_none(),
            "hook woke with daemon offline"
        );
        Ok(())
    }
}
