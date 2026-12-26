//! Device registration and local bindings for repeat requests.
use crate::daemon::{read_config, read_token};
use crate::messages::Msg;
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
use tokio::{
    sync::{Notify, watch},
    time::sleep,
};
use uuid::Uuid;
use zeroize::Zeroizing;

const ENDPOINT: &str = "/v1/enroll";
const STATUS: &str = "/v1/enroll/status";

fn now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

fn origin(server: &str) -> Result<String> {
    let url = Url::parse(server).context(Msg::InvalidOrigin.text())?;
    let base = url.origin().ascii_serialization();
    ensure!(
        server == base || server == format!("{base}/"),
        Msg::OriginFormat.text()
    );
    match url.scheme() {
        "wss" => Ok(base.replacen("wss:", "https:", 1)),
        "ws" if url.host_str() == Some("127.0.0.1") && url.port().is_some() => {
            Ok(base.replacen("ws:", "http:", 1))
        }
        _ => bail!(Msg::LocalOrigin.text()),
    }
}

fn digest(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    #[serde(skip_serializing_if = "Option::is_none")]
    person_name: Option<String>,
    muse_name: String,
}

fn profile(input: impl BufRead) -> Result<Value> {
    let mut line = Vec::new();
    input.take(4097).read_until(b'\n', &mut line)?;
    ensure!(line.len() <= 4096, Msg::ProfileSize.text());
    let mut profile: Profile =
        serde_json::from_slice(&line).map_err(|_| anyhow::anyhow!(Msg::ProfileFormat.text()))?;
    for name in std::iter::once(&mut profile.muse_name).chain(profile.person_name.as_mut()) {
        let trimmed = name.trim();
        ensure!(
            (1..=64).contains(&trimmed.chars().count()) && !name.chars().any(char::is_control),
            Msg::NameFormat.text()
        );
        *name = trimmed.to_owned();
    }
    Ok(serde_json::to_value(profile)?)
}

fn authorized_body(profile: &Value) -> Result<Vec<u8>> {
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    provisioning: bool,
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
        Msg::BindingPermissions.text()
    );
    let record = serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| anyhow::anyhow!(Msg::BindingInvalid.text()))?;
    Ok(Some(record))
}

fn verify_bound_key(record: &Binding, origin: &str, token: &str) -> Result<DeviceKey> {
    let key = DeviceKey::from_hex(token).context(Msg::InvalidDeviceKey.text())?;
    ensure!(
        record.origin == origin && record.public_key_digest == digest(key.public_hex()),
        Msg::BindingMismatch.text()
    );
    Ok(key)
}

// Unbound administrator-issued seeds remain usable with the existing daemon.
// Self-registered keys must stay bound even when used via recover or daemon.
pub(crate) fn check_binding(path: &Path, server: &str, token: &str) -> Result<()> {
    if let Some(record) = binding(&binding_path(path))? {
        ensure!(!record.provisioning, Msg::KeyUnavailable.text());
        verify_bound_key(&record, &origin(server)?, token)?;
    }
    Ok(())
}

fn publish(dir: &Path, path: &Path, bytes: &[u8], replace_pending: bool) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    if replace_pending {
        temp.persist(path)
    } else {
        temp.persist_noclobber(path)
    }
    .map_err(|_| anyhow::anyhow!(Msg::BindingWrite.text()))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn finish(dir: &Path, path: &Path, mut record: Binding) -> Result<()> {
    if record.provisioning {
        record.provisioning = false;
        publish(dir, path, &serde_json::to_vec(&record)?, true)?;
    }
    Ok(())
}

fn device(token: &Path, origin: &str, profile: &Value, request: &[u8]) -> Result<DeviceKey> {
    let dir = token.parent().context(Msg::MissingKeyDirectory.text())?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o777 == 0o700,
        Msg::KeyDirectoryPermissions.text()
    );
    // Serialize only the two local files. The lock is released before HTTP.
    let directory = File::open(dir)?;
    directory.lock()?;
    let path = binding_path(token);
    let profile_digest = digest(serde_json::to_vec(profile)?);
    let existing = binding(&path)?;
    let missing =
        matches!(fs::symlink_metadata(token), Err(e) if e.kind()==io::ErrorKind::NotFound);
    let resume = existing.is_some();
    if let Some(record) = existing {
        ensure!(record.origin == origin, Msg::BindingMismatch.text());
        // 0.2.0 hashed the signed request including owner_authorized.
        ensure!(
            record.profile_digest == profile_digest || record.profile_digest == digest(request),
            Msg::ProfileMismatch.text()
        );
        if !missing {
            let seed = Zeroizing::new(read_token(token).context(Msg::KeyUnavailable.text())?);
            let key = verify_bound_key(&record, origin, &seed)?;
            finish(dir, &path, record)?;
            return Ok(key);
        }
        // Only this marker proves a missing key was never submitted. A
        // completed (including legacy) binding still needs its original key.
        ensure!(record.provisioning, Msg::KeyUnavailable.text());
    }
    ensure!(missing, Msg::UnboundKey.text());
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *bytes).map_err(|_| anyhow::anyhow!(Msg::KeyGeneration.text()))?;
    let seed = Zeroizing::new(hex::encode(*bytes));
    let key = DeviceKey::from_hex(&seed).context(Msg::KeyGeneration.text())?;
    let record = Binding {
        origin: origin.to_owned(),
        profile_digest,
        public_key_digest: digest(key.public_hex()),
        provisioning: true,
    };
    publish(dir, &path, &serde_json::to_vec(&record)?, resume)?;
    publish(dir, token, seed.as_bytes(), false)?;
    finish(dir, &path, record)?;
    Ok(key)
}

fn validate(reply: Value, origin: &str, key: &DeviceKey) -> Result<Value> {
    let fingerprint = &digest(key.public_hex())[..16];
    ensure!(
        reply["op"] == "enroll" && reply["fingerprint"] == fingerprint,
        Msg::FingerprintMismatch.text()
    );
    match reply["status"].as_str() {
        Some("pending") => {
            let link = reply["approval_url"]
                .as_str()
                .context(Msg::MissingActivationLink.text())?;
            let expires = reply["expires_at"]
                .as_i64()
                .context(Msg::MissingExpiry.text())?;
            ensure!(
                expires > now()?
                    && link
                        .strip_prefix(&format!("{origin}/register/"))
                        .is_some_and(|id| id.len() == 32
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
                Msg::InvalidActivationLink.text()
            );
            Ok(
                json!({"op":"enroll","status":"pending","message":Msg::Pending.text(),
                    "fingerprint":fingerprint,"approval_url":link,"expires_at":expires,
                    "activation_card":{"label":Msg::ActivationLabel.text(),"url":link,
                        "fingerprint":fingerprint,"expires_at":expires}}),
            )
        }
        Some("expired") => Ok(json!({"op":"enroll","status":"expired",
            "code":"expired","message":Msg::ActivationExpired.text()})),
        Some("active") => {
            for k in ["muse_id", "device_id"] {
                ensure!(
                    reply[k]
                        .as_str()
                        .is_some_and(|id| (1..=128).contains(&id.len())
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))),
                    Msg::InvalidIds.text()
                );
            }
            Ok(
                json!({"op":"enroll","status":"active","message":Msg::Activated.text(),"fingerprint":fingerprint,"muse_id":reply["muse_id"],"device_id":reply["device_id"]}),
            )
        }
        _ => bail!(Msg::InvalidStatus.text()),
    }
}

pub async fn run(path: &str, owner_approved: bool) -> Result<()> {
    let cfg = read_config(path)?;
    let origin = origin(&cfg.server)?;
    let profile = profile(io::stdin().lock())?;
    ensure!(cfg.token_file.is_absolute(), Msg::TokenAbsolute.text());
    // A preview never opens a key, creates a directory or contacts the service.
    if !owner_approved {
        let key_action = if cfg.token_file.try_exists()? {
            "reuse_device_key"
        } else {
            "save_device_key"
        };
        let preview = json!({
            "op":"enroll", "status":"preview_only", "origin":origin, "profile":profile,
            "token_file":cfg.token_file.to_string_lossy(),
            "planned_actions":[key_action, "request_pairing"], "actions_performed":[]
        });
        println!("{preview}");
        return Ok(());
    }
    let request = authorized_body(&profile)?;
    let key = device(&cfg.token_file, &origin, &profile, &request)?;
    let reply = exchange(&client()?, &origin, &key, ENDPOINT, request).await?;
    println!("{reply}");
    Ok(())
}

fn failure(code: &str, message: Msg) -> anyhow::Error {
    anyhow::Error::msg(json!({"op":"error","code":code,"message":message.text()}))
}

fn transport_error(error: &reqwest::Error) -> anyhow::Error {
    let code = crate::http::transport_code(error);
    let message = match code {
        "dns" => Msg::EnrollmentDns,
        "timeout" => Msg::EnrollmentTimeout,
        _ => Msg::EnrollmentConnection,
    };
    failure(code, message)
}

fn client() -> Result<Client> {
    crate::http::client(Duration::from_secs(20))
        .build()
        .map_err(|error| transport_error(&error))
}

async fn exchange(
    http: &Client,
    origin: &str,
    key: &DeviceKey,
    endpoint: &str,
    body: Vec<u8>,
) -> Result<Value> {
    let proof = key.post_proof(origin, endpoint, now()?, &Uuid::new_v4().to_string(), &body);
    let response = http
        .post(format!("{origin}{endpoint}"))
        .header("Accept-Language", crate::language::tag())
        .header("Authorization", format!("MuseLink {proof}"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|error| transport_error(&error))?;
    let status = response.status().as_u16();
    if status != 200 {
        let (code, message) = if status == 429 {
            ("rate_limited", Msg::EnrollmentRate)
        } else {
            ("http", Msg::EnrollmentFailed)
        };
        let mut error =
            json!({"op":"error","code":code,"message":message.text(),"http_status":status});
        if let Some(seconds) = crate::http::retry_after(response.headers()) {
            error["retry_after"] = json!(seconds);
        }
        return Err(anyhow::Error::msg(error));
    }
    let bytes = crate::http::read_body(response, 8192, Msg::EnrollmentSize)
        .await
        .map_err(|error| match error.downcast_ref::<reqwest::Error>() {
            Some(cause) => transport_error(cause),
            None => failure("invalid_response", Msg::EnrollmentSize),
        })?;
    let invalid = || failure("invalid_response", Msg::EnrollmentResponse);
    let data = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let checked = validate(data, origin, key).map_err(|_| invalid())?;
    if checked["status"] == "expired" {
        return Err(anyhow::Error::msg(checked));
    }
    Ok(checked)
}

fn retry_delay(error: &anyhow::Error, backoff: u64) -> Option<u64> {
    let detail = error.downcast_ref::<Value>()?;
    let retryable = match detail["code"].as_str()? {
        "dns" | "timeout" | "connection" | "rate_limited" => true,
        "http" => matches!(detail["http_status"].as_u64()?, 408 | 500..=599),
        _ => false,
    };
    retryable.then(|| {
        detail["retry_after"]
            .as_u64()
            .unwrap_or_default()
            .max(backoff)
    })
}

// Read only the enrolled key. No profile, proposal or owner activation is
// created by this command. A hint causes a signed status check, never success.
pub async fn activation(path: &str) -> Result<()> {
    let cfg = read_config(path)?;
    let origin = origin(&cfg.server)?;
    ensure!(cfg.token_file.is_absolute(), Msg::TokenAbsolute.text());
    let record = binding(&binding_path(&cfg.token_file))?
        .filter(|record| !record.provisioning)
        .context(Msg::KeyUnavailable.text())?;
    let token = Zeroizing::new(read_token(&cfg.token_file).context(Msg::KeyUnavailable.text())?);
    let key = verify_bound_key(&record, &origin, &token)?;
    drop(token);
    let http = client()?;
    let pending = exchange(&http, &origin, &key, STATUS, b"{}".to_vec()).await?;
    if pending["status"] == "active" {
        println!("{pending}");
        return Ok(());
    }
    let id = pending["approval_url"]
        .as_str()
        .and_then(|url| url.rsplit('/').next())
        .context(Msg::MissingActivationLink.text())?;
    let request = serde_json::to_vec(&json!({"request_id":id}))?;
    let expires = pending["expires_at"]
        .as_i64()
        .context(Msg::MissingExpiry.text())?;
    let (health, online) = watch::channel(false);
    let refresh = Notify::new();
    let watch = crate::remote::enrollment_watch(&cfg.server, &key, &health, &refresh);
    let wait = async {
        let mut retry = None;
        let mut backoff = 6;
        loop {
            let remaining = (expires - now()?).max(0) as u64;
            let interval = if *online.borrow() { 30 } else { 6 };
            tokio::select! {
                _ = sleep(Duration::from_secs(remaining.min(retry.unwrap_or(interval)))) => {},
                _ = refresh.notified(), if retry.is_none() => {},
            }
            // One final read at expiry handles an approval just before the deadline.
            match exchange(&http, &origin, &key, STATUS, request.clone()).await {
                Ok(state) if state["status"] == "active" => {
                    println!("{state}");
                    return Ok(());
                }
                Ok(state) => {
                    ensure!(
                        state["approval_url"] == pending["approval_url"]
                            && state["expires_at"] == pending["expires_at"],
                        failure("invalid_response", Msg::EnrollmentResponse)
                    );
                    retry = None;
                    backoff = 6;
                }
                Err(error) => {
                    retry = retry_delay(&error, backoff);
                    if retry.is_none() || now()? >= expires {
                        return Err(error);
                    }
                    backoff = (backoff * 2).min(60);
                }
            }
        }
    };
    tokio::select! {
        result = watch => result,
        result = wait => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolver_failure_reports_dns_without_the_address_or_internal_reason() -> Result<()> {
        struct OfflineResolver;
        impl reqwest::dns::Resolve for OfflineResolver {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err(io::Error::other("private resolver details").into()) })
            }
        }
        let http = crate::http::client(Duration::from_secs(2))
            .dns_resolver(std::sync::Arc::new(OfflineResolver))
            .build()?;
        let err = http
            .get("https://example.invalid/secret")
            .send()
            .await
            .unwrap_err();
        let report = transport_error(&err);
        assert_eq!(
            report.downcast_ref::<Value>(),
            Some(&json!({"op":"error","code":"dns","message":Msg::EnrollmentDns.text()}))
        );
        Ok(())
    }

    #[test]
    fn parallel_registration_selects_one_durable_identity() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("private/device.token");
        let name = json!({"muse_name":"Muse"});
        let body = authorized_body(&name)?;
        let barrier = std::sync::Barrier::new(2);
        let initialize = || -> Result<String> {
            barrier.wait();
            Ok(device(&path, "https://example.invalid", &name, &body)?.public_hex())
        };
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(initialize);
            let right = scope.spawn(initialize);
            (left.join().unwrap(), right.join().unwrap())
        });
        let first = left?;
        ensure!(first == right?);
        let binding = binding(&binding_path(&path))?.unwrap();
        ensure!(!binding.provisioning && binding.public_key_digest == digest(&first));
        ensure!(
            DeviceKey::from_hex(&read_token(&path)?)
                .unwrap()
                .public_hex()
                == first
        );
        Ok(())
    }

    #[test]
    fn length_applies_to_the_normalized_registration_name() -> Result<()> {
        let input = |name: &str| profile(json!({"muse_name":name}).to_string().as_bytes());
        let name = "林".repeat(64);
        assert_eq!(input(&format!(" {name} "))?, input(&name)?);
        assert!(input(&format!(" {name}林 ")).is_err());
        assert!(input(&format!("{name}\n")).is_err());
        Ok(())
    }
}
