use crate::{
    command::Op,
    inbox::{Filter, Inbox, OversizedEnvelope},
    remote::{Remote, error},
};
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    time::timeout,
};
use tokio_util::codec::{Framed, LinesCodec};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) server: String,
    // Keep old TOML readable. Only an authenticated directory adds a route.
    #[serde(default, rename = "groups")]
    _legacy_groups: Vec<String>,
    pub(crate) token_file: PathBuf,
    socket_path: Option<PathBuf>,
}

fn expand(path: &Path) -> Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(rest) => Ok(PathBuf::from(std::env::var_os("HOME").context("HOME missing")?).join(rest)),
        Err(_) => Ok(path.to_owned()),
    }
}

pub(crate) fn read_token(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o777 == 0o600,
        "token_file must be a regular file with permissions 0600"
    );
    let token = fs::read_to_string(path)?.trim().to_owned();
    ensure!(
        (1..=1024).contains(&token.len()) && !token.chars().any(char::is_whitespace),
        "invalid token file"
    );
    Ok(token)
}

fn lock_directory(path: &Path) -> Result<File> {
    let dir = path.parent().context("invalid socket path")?;
    ensure!(
        path.is_absolute(),
        "socket_path must be absolute or start with ~/"
    );
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o777 == 0o700,
        "socket directory must be private (0700)"
    );

    // Serialize startup before looking at a socket left behind by a crash.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("daemon.lock"))?;
    lock.try_lock()
        .context("another daemon owns this directory")?;
    Ok(lock)
}

fn bind(path: &Path) -> Result<(UnixListener, File, Inbox)> {
    let lock = lock_directory(path)?;
    let dir = path.parent().context("invalid socket path")?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            meta.file_type().is_socket(),
            "socket_path already exists and is not a socket"
        );
        ensure!(
            matches!(std::os::unix::net::UnixStream::connect(path),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused),
            "socket already in use"
        );
        fs::remove_file(path)?;
    }
    let socket = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    let db_path = dir.join("inbox.sqlite3");
    let db = Inbox::open(&db_path)?;
    fs::set_permissions(db_path, Permissions::from_mode(0o600))?;
    Ok((socket, lock, db))
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Ping,
    Pull {
        group_id: Option<String>,
        limit: Option<usize>,
        #[serde(default)]
        with_receipt: bool,
        #[serde(default)]
        personal_only: bool,
        #[serde(default)]
        wake_only: bool,
    },
    Ack {
        msg_ids: Vec<String>,
        receipt: Option<String>,
    },
    UnreadCount {
        group_id: Option<String>,
    },
    Members {
        group_id: String,
    },
    Post {
        data: Value,
    },
}

struct Bridge {
    db: Inbox,
    remote: Arc<Remote>,
}

impl Bridge {
    async fn dispatch(&self, line: &str) -> Result<Vec<Value>> {
        let Ok(request) = serde_json::from_str::<Request>(line) else {
            if let Ok(body) = serde_json::from_str::<Value>(line)
                && let Ok(op) = serde_json::from_value::<Op>(body["op"].clone())
            {
                return Ok(vec![self.remote.command(op, body).await]);
            }
            return Ok(vec![error(
                "invalid_request",
                "Malformed or unsupported request",
            )]);
        };
        let delivery = if matches!(
            request,
            Request::Pull { .. } | Request::Ack { .. } | Request::UnreadCount { .. }
        ) {
            let Some(guard) = self.remote.delivery_guard().await else {
                return Ok(vec![error("offline", "Waiting for a verified directory")]);
            };
            Some(guard)
        } else {
            None
        };
        let response = match request {
            Request::Ping => json!({"op":"pong"}),
            Request::Pull {
                group_id,
                limit,
                with_receipt,
                personal_only,
                wake_only,
            } => {
                if personal_only && group_id.is_some() {
                    return Ok(vec![error(
                        "invalid_scope",
                        "Choose personal_only or group_id",
                    )]);
                }
                let limit = limit.unwrap_or(50);
                if limit == 0 {
                    return Ok(vec![error("invalid_limit", "limit must be positive")]);
                }
                let receipt = with_receipt.then(|| uuid::Uuid::new_v4().to_string());
                let rows = match self
                    .db
                    .claim(
                        group_id,
                        limit,
                        receipt.clone(),
                        Filter {
                            personal_only,
                            wake_only,
                        },
                    )
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) if e.is::<OversizedEnvelope>() => {
                        return Ok(vec![error(
                            "envelope_too_large",
                            "Message retained: exceeds wake budget",
                        )]);
                    }
                    Err(e) => return Err(e),
                };
                let mut output = Vec::with_capacity(rows.len() + 1);
                for data in rows {
                    output.push(json!({"op":"msg","data":data}));
                }
                let mut end = json!({"op":"end","count":output.len()});
                if !output.is_empty()
                    && let Some(id) = receipt
                {
                    end["receipt"] = Value::String(id);
                }
                output.push(end);
                return Ok(output);
            }
            Request::Ack { msg_ids, receipt } => {
                if msg_ids.len() > 50 {
                    return Ok(vec![error("invalid_limit", "One batch has at most 50 IDs")]);
                }
                let count = self.db.ack(msg_ids, receipt).await?;
                drop(delivery);
                if count > 0 {
                    // The outbox survives shutdown, including after the server
                    // commits its ACK but before this process sees the response.
                    let _ = timeout(Duration::from_secs(3), self.remote.flush_acks()).await;
                }
                json!({"op":"acked","count":count})
            }
            Request::UnreadCount { group_id } => {
                json!({"op":"unread_count","count":self.db.count(group_id).await?})
            }
            Request::Members { group_id } => self
                .remote
                .members(&group_id)
                .await
                .unwrap_or_else(|_| error("members_unavailable", "Cannot fetch members")),
            Request::Post { data } => self.remote.post(&data).await,
        };
        Ok(vec![response])
    }

    async fn serve(&self, stream: UnixStream) -> Result<()> {
        let mut frames = Framed::new(stream, LinesCodec::new_with_max_length(128 * 1024));
        let idle = Duration::from_secs(30);
        while let Some(line) = timeout(idle, frames.next()).await? {
            let responses = self
                .dispatch(&line?)
                .await
                .unwrap_or_else(|_| vec![error("storage_error", "Local queue operation failed")]);
            for response in responses {
                timeout(idle, frames.send(response.to_string())).await??;
            }
        }
        Ok(())
    }
}

pub(crate) fn read_config(config: &str) -> Result<Config> {
    let mut cfg: Config = toml::from_str(&fs::read_to_string(config)?).map_err(|_| {
        anyhow::anyhow!(
            "invalid configuration: expected server, token_file and optional socket_path and groups"
        )
    })?;
    cfg.token_file = expand(&cfg.token_file)?;
    Ok(cfg)
}

fn settings(config: &str) -> Result<(String, String, PathBuf)> {
    let cfg = read_config(config)?;
    let token = read_token(&cfg.token_file)?;
    crate::enroll::check_binding(&cfg.token_file, &cfg.server, &token)?;
    let path = expand(
        cfg.socket_path
            .as_deref()
            .unwrap_or(Path::new("~/.local/share/muselink/bridge.sock")),
    )?;
    Ok((cfg.server, token, path))
}

pub async fn recover(config: &str) -> Result<()> {
    let (server, token, path) = settings(config)?;
    let _lock = lock_directory(&path)?;
    let db_path = path
        .parent()
        .context("invalid socket path")?
        .join("inbox.sqlite3");
    let meta = fs::symlink_metadata(&db_path)?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o777 == 0o600,
        "recovery requires a trusted private inbox.sqlite3 (0600)"
    );
    Remote::recover(&server, &token, Inbox::open(&db_path)?).await?;
    println!("{}", json!({"op":"recovered","next":"start_daemon"}));
    Ok(())
}

pub async fn run(config: &str) -> Result<()> {
    let (server, token, path) = settings(config)?;
    let (listener, _lock, db) = bind(&path)?;
    let remote = Remote::start(&server, &token, db.clone()).await?;
    drop(token);
    let bridge = Arc::new(Bridge { db, remote });
    let clients = Arc::new(Semaphore::new(64));
    loop {
        let permit = clients.clone().acquire_owned().await?;
        let (stream, _) = listener.accept().await?;
        let bridge = bridge.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = bridge.serve(stream).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_zero_group_configurations_parse() -> Result<()> {
        for groups in ["", "groups = []", "groups = [\"stale\"]"] {
            let _: Config = toml::from_str(&format!(
                "server='wss://example.invalid'\ntoken_file='~/.config/muselink/device.token'\n{groups}"
            ))?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn private_socket_and_token() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("run/bridge.sock");
        let bound = bind(&path)?;
        for (file, mode) in [(path.as_path(), 0o600), (path.parent().unwrap(), 0o700)] {
            assert_eq!(fs::metadata(file)?.permissions().mode() & 0o777, mode);
        }
        assert!(bind(&path).is_err());
        drop(bound);
        drop(bind(&path)?);
        let token = tmp.path().join("token");
        fs::write(&token, "test\n")?;
        fs::set_permissions(&token, Permissions::from_mode(0o644))?;
        assert!(read_token(&token).is_err());
        fs::set_permissions(&token, Permissions::from_mode(0o600))?;
        assert_eq!(read_token(&token)?, "test");
        assert!(bind(&token).is_err());
        assert_eq!(fs::read_to_string(&token)?, "test\n");
        Ok(())
    }
}
