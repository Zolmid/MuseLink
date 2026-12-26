mod enrollment {
    use super::*;
    use tokio::io::AsyncWriteExt;

    const OWNER: &str = "Owner & user";
    const MUSE: &str = "Muse <test>";

    async fn register_cli(dir: &TempDir, approved: bool) -> Result<Value> {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_muselink"));
        cmd.env_remove("MUSELINK_TEST_ADMIN")
            .env("HOME", dir.path())
            .arg("register")
            .arg(dir.path().join("config.toml"));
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
        let path = dir.path().join("token");
        if !approved {
            ensure!(
                !out.status.success() && !path.exists(),
                "missing local approval was accepted"
            );
            return Ok(Value::Null);
        }
        ensure!(out.status.success(), "enrollment CLI failed");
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
        authorized: bool,
    ) -> Result<reqwest::RequestBuilder> {
        let body = serde_json::to_vec(&json!({
            "person_name":OWNER, "muse_name":MUSE, "owner_authorized":authorized
        }))?;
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
            !lower.contains("captcha") && !lower.contains("turnstile") && !lower.contains("<script"),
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
        let root = dir.path().display();
        fs::write(
            dir.path().join("config.toml"),
            format!(
                "server='ws://127.0.0.1:{port}'\ntoken_file='{root}/token'\nsocket_path='{root}/bridge.sock'\n"
            ),
        )?;
        register_cli(&dir, false).await?;
        let pending = register_cli(&dir, true).await?;
        ensure!(
            pending["op"] == "enroll" && pending["status"] == "pending",
            "expected pending enrollment"
        );
        let file = dir.path().join("token");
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

        ensure!(
            !status(signed_enrollment(&origin, &key, false)?)
                .await?
                .is_success(),
            "missing owner authorization accepted"
        );
        let retry = signed_enrollment(&origin, &key, true)?;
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
            !status(signed(port, &dir, &groups)?).await?.is_success(),
            "unapproved device can authenticate"
        );

        let approve = || status(submit(&origin, "yes", &confirmation));
        let (a, b) = tokio::try_join!(approve(), approve())?;
        ensure!(
            a.is_success() ^ b.is_success(),
            "expected exactly one successful approval"
        );
        ensure!(!approve().await?.is_success(), "approval replay succeeded");
        let active = register_cli(&dir, true).await?;
        ensure!(
            active["op"] == "enroll"
                && active["status"] == "active"
                && active["fingerprint"] == fp
                && active["device_id"].is_string()
                && active["muse_id"].is_string()
                && active.get("approval_url").is_none()
                && fs::read_to_string(file)? == seed,
            "registration retry changed device identity"
        );
        let daemon = Daemon::start(dir.path())?;
        let me = daemon.request(groups).await?;
        ensure!(
            me["muse_id"] == active["muse_id"] && me["groups"] == json!([]),
            "expected a new zero-group account"
        );
        let first = daemon
            .request(write_op(json!({"op":"create","group_name":"First group"})))
            .await?;
        ensure!(
            first["role"] == "owner" && first["owner_muse_id"] == active["muse_id"],
            "first group ownership mismatch"
        );
        Ok(())
    }
}
