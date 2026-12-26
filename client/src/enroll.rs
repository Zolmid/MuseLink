//! Device registration and local bindings for repeat requests.
use crate::daemon::{read_config, read_token};
use anyhow::{Context, Result, bail, ensure};
use muselink_auth::DeviceKey;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufRead, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const ENDPOINT: &str = "/v1/enroll";

fn now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

fn origin(server: &str) -> Result<String> {
    let url = Url::parse(server).context("invalid service origin")?;
    let base = url.origin().ascii_serialization();
    ensure!(
        server == base || server == format!("{base}/"),
        "expected a canonical WebSocket origin without credentials, path or query"
    );
    match url.scheme() {
        "wss" => Ok(base.replacen("wss:", "https:", 1)),
        "ws" if url.host_str() == Some("127.0.0.1") && url.port().is_some() => {
            Ok(base.replacen("ws:", "http:", 1))
        }
        _ => bail!("expected wss://HOST or local ws://127.0.0.1:PORT"),
    }
}

fn digest(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    person_name: String,
    muse_name: String,
}

fn profile(input: impl BufRead) -> Result<Value> {
    let mut line = Vec::new();
    input.take(4097).read_until(b'\n', &mut line)?;
    ensure!(line.len() <= 4096, "registration input too long");
    let profile: Profile = serde_json::from_slice(&line)
        .map_err(|_| anyhow::anyhow!("expected one JSON line with person_name and muse_name"))?;
    for name in [&profile.person_name, &profile.muse_name] {
        ensure!(
            !name.trim().is_empty()
                && name.chars().count() <= 64
                && !name.chars().any(char::is_control),
            "each display name must contain 1 to 64 non-control characters"
        );
    }
    Ok(json!({
        "person_name":profile.person_name.trim(),
        "muse_name":profile.muse_name.trim()
    }))
}

fn legacy_body(profile: &Value) -> Result<Vec<u8>> {
    let mut body = profile.clone();
    body["owner_authorized"] = json!(true);
    Ok(serde_json::to_vec(&body)?)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    origin: String,
    profile_digest: String,
    public_key_digest: String,
}

fn binding_path(token: &Path) -> PathBuf {
    let mut name = token.as_os_str().to_owned();
    name.push(".enroll");
    name.into()
}

fn binding(path: &Path) -> Result<Option<Binding>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o777 == 0o600 && meta.len() <= 4096,
        "expected a private enrollment record (0600)"
    );
    let record = serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| anyhow::anyhow!("invalid enrollment record"))?;
    Ok(Some(record))
}

fn verify_bound_key(record: &Binding, origin: &str, token: &str) -> Result<DeviceKey> {
    let key = DeviceKey::from_hex(token).context("invalid local device key")?;
    ensure!(
        record.origin == origin && record.public_key_digest == digest(key.public_hex()),
        "device belongs to a different service or enrollment record"
    );
    Ok(key)
}

// Unbound administrator-issued seeds remain usable with the existing daemon.
// Self-registered keys must stay bound even when used via recover or daemon.
pub(crate) fn check_binding(path: &Path, server: &str, token: &str) -> Result<()> {
    if let Some(record) = binding(&binding_path(path))? {
        verify_bound_key(&record, &origin(server)?, token)?;
    }
    Ok(())
}

fn write_new(dir: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path).map_err(|_| {
        anyhow::anyhow!("cannot create private enrollment files without overwriting existing data")
    })?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn device(token: &Path, origin: &str, profile: &Value) -> Result<DeviceKey> {
    ensure!(
        token.is_absolute(),
        "token_file must be absolute or start with ~/"
    );
    let dir = token.parent().context("missing device key directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o777 == 0o700,
        "device key directory must be private (0700)"
    );
    let path = binding_path(token);
    let profile_digest = digest(serde_json::to_vec(profile)?);
    if let Some(record) = binding(&path)? {
        // 0.2.0 hashed the whole legacy request, including its extra field.
        ensure!(
            record.profile_digest == profile_digest
                || record.profile_digest == digest(legacy_body(profile)?),
            "retry with the original names or choose a separate device directory"
        );
        let seed = Zeroizing::new(read_token(token).context(
            "enrollment key unavailable; restore the matching files or choose a fresh directory",
        )?);
        return verify_bound_key(&record, origin, &seed);
    }
    ensure!(
        matches!(fs::symlink_metadata(token), Err(e) if e.kind()==io::ErrorKind::NotFound),
        "refusing to enroll an existing key without a matching registration record"
    );
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *bytes).map_err(|_| anyhow::anyhow!("device key generation failed"))?;
    let seed = Zeroizing::new(hex::encode(*bytes));
    let key = DeviceKey::from_hex(&seed).context("device key generation failed")?;
    let record = Binding {
        origin: origin.to_owned(),
        profile_digest,
        public_key_digest: digest(key.public_hex()),
    };
    // Publish the binding first, so concurrent invocations cannot submit
    // different keys. Interrupted initialization fails closed before upload.
    write_new(dir, &path, &serde_json::to_vec(&record)?)?;
    write_new(dir, token, seed.as_bytes())?;
    Ok(key)
}

fn validate(reply: Value, origin: &str, key: &DeviceKey) -> Result<Value> {
    let fingerprint = &digest(key.public_hex())[..16];
    ensure!(
        reply["op"] == "enroll" && reply["fingerprint"] == fingerprint,
        "registration fingerprint or operation mismatch"
    );
    match reply["status"].as_str() {
        Some("pending") => {
            let link = reply["approval_url"]
                .as_str()
                .context("missing approval URL")?;
            let expires = reply["expires_at"]
                .as_i64()
                .context("missing approval deadline")?;
            ensure!(
                expires > now()?
                    && link
                        .strip_prefix(&format!("{origin}/register/"))
                        .is_some_and(|id| id.len() == 32
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
                "expired or invalid approval URL"
            );
            Ok(
                json!({"op":"enroll","status":"pending","fingerprint":fingerprint,"approval_url":link,"expires_at":expires}),
            )
        }
        Some("active") => {
            for k in ["muse_id", "device_id"] {
                ensure!(
                    reply[k]
                        .as_str()
                        .is_some_and(|id| (1..=128).contains(&id.len())
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))),
                    "invalid registration identifiers"
                );
            }
            Ok(
                json!({"op":"enroll","status":"active","fingerprint":fingerprint,"muse_id":reply["muse_id"],"device_id":reply["device_id"]}),
            )
        }
        _ => bail!("registration did not return pending or active status"),
    }
}

pub async fn run(path: &str, legacy_approval: bool) -> Result<()> {
    let cfg = read_config(path)?;
    let origin = origin(&cfg.server)?;
    let profile = profile(io::stdin().lock())?;
    let key = device(&cfg.token_file, &origin, &profile)?;
    let request = if legacy_approval {
        legacy_body(&profile)?
    } else {
        serde_json::to_vec(&profile)?
    };
    let proof = key.post_proof(
        &origin,
        ENDPOINT,
        now()?,
        &Uuid::new_v4().to_string(),
        &request,
    );
    let mut response = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()?
        .post(format!("{origin}{ENDPOINT}"))
        .header("Authorization", format!("MuseLink {proof}"))
        .header("Content-Type", "application/json")
        .body(request)
        .send()
        .await
        .map_err(|_| {
            anyhow::anyhow!("registration unavailable; retry with the same configuration and names")
        })?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "registration failed (HTTP {}); keep your existing local key",
        response.status().as_u16()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 8192,
            "oversized registration response"
        );
        bytes.extend_from_slice(&chunk);
    }
    let reply = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid registration response"))?;
    println!("{}", validate(reply, &origin, &key)?);
    Ok(())
}
