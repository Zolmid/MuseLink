use crate::messages::Msg;
use crate::{
    command::Op,
    files::Files,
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

pub(crate) const DEFAULT_SOCKET: &str = "~/.local/share/muselink/bridge.sock";

impl Config {
    pub(crate) fn socket_path(&self) -> Result<PathBuf> {
        let path = expand(
            self.socket_path
                .as_deref()
                .unwrap_or(Path::new(DEFAULT_SOCKET)),
        )?;
        ensure!(path.is_absolute(), Msg::SocketAbsolute.text());
        Ok(path)
    }
}

pub(crate) fn expand(path: &Path) -> Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(rest) => Ok(
            PathBuf::from(std::env::var_os("HOME").context(Msg::HomeMissing.text())?).join(rest),
        ),
        Err(_) => Ok(path.to_owned()),
    }
}

pub(crate) fn read_token(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o777 == 0o600,
        Msg::TokenPermissions.text()
    );
    let token = fs::read_to_string(path)?.trim().to_owned();
    ensure!(
        (1..=1024).contains(&token.len()) && !token.chars().any(char::is_whitespace),
        Msg::InvalidToken.text()
    );
    Ok(token)
}

fn lock_directory(path: &Path) -> Result<File> {
    let dir = path.parent().context(Msg::SocketPath.text())?;
    ensure!(path.is_absolute(), Msg::SocketAbsolute.text());
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o777 == 0o700,
        Msg::SocketPermissions.text()
    );

    // Serialize startup before looking at a socket left behind by a crash.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("daemon.lock"))?;
    lock.try_lock().context(Msg::DaemonActive.text())?;
    Ok(lock)
}

fn bind(path: &Path) -> Result<(UnixListener, File, Inbox)> {
    let lock = lock_directory(path)?;
    let dir = path.parent().context(Msg::SocketPath.text())?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(meta.file_type().is_socket(), Msg::SocketOccupied.text());
        ensure!(
            matches!(std::os::unix::net::UnixStream::connect(path),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused),
            Msg::SocketBusy.text()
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
    files: Arc<Files>,
}

impl Bridge {
    async fn dispatch(&self, body: &Value) -> Result<Vec<Value>> {
        if let Some(result) = self.files.dispatch(body).await {
            return Ok(vec![result]);
        }
        let Ok(request) = Request::deserialize(body) else {
            if let Ok(op) = Op::deserialize(&body["op"]) {
                return Ok(vec![self.remote.command(op, body).await]);
            }
            return Ok(vec![error("invalid_request", Msg::InvalidRequest.text())]);
        };
        let delivery = if matches!(
            request,
            Request::Pull { .. } | Request::Ack { .. } | Request::UnreadCount { .. }
        ) {
            let Some(guard) = self.remote.delivery_guard().await else {
                return Ok(vec![error("offline", Msg::DirectoryPending.text())]);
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
                    return Ok(vec![error("invalid_scope", Msg::InvalidScope.text())]);
                }
                let limit = limit.unwrap_or(50);
                if limit == 0 {
                    return Ok(vec![error("invalid_limit", Msg::InvalidLimit.text())]);
                }
                let batch = match self
                    .db
                    .claim(
                        group_id,
                        limit,
                        with_receipt.then(|| uuid::Uuid::new_v4().to_string()),
                        Filter {
                            personal_only,
                            wake_only,
                        },
                    )
                    .await
                {
                    Ok(batch) => batch,
                    Err(e) if e.is::<OversizedEnvelope>() => {
                        return Ok(vec![error("envelope_too_large", Msg::WakeTooLarge.text())]);
                    }
                    Err(e) => return Err(e),
                };
                let mut output = Vec::with_capacity(batch.messages.len() + 1);
                for data in batch.messages {
                    output.push(json!({"op":"msg","data":data}));
                }
                let mut end = json!({"op":"end","count":output.len()});
                if !output.is_empty()
                    && let Some(id) = batch.receipt
                {
                    end["receipt"] = Value::String(id);
                }
                output.push(end);
                return Ok(output);
            }
            Request::Ack { msg_ids, receipt } => {
                if msg_ids.len() > 50 {
                    return Ok(vec![error("invalid_limit", Msg::AckLimit.text())]);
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
            Request::Members { group_id } => {
                self.remote.members(&group_id).await.unwrap_or_else(|_| {
                    error("members_unavailable", Msg::MembersUnavailable.text())
                })
            }
            Request::Post { data } => self.remote.post(&data).await,
        };
        Ok(vec![response])
    }

    async fn serve(&self, stream: UnixStream) -> Result<()> {
        let mut frames = Framed::new(stream, LinesCodec::new_with_max_length(128 * 1024));
        let idle = Duration::from_secs(30);
        while let Some(line) = timeout(idle, frames.next()).await? {
            let body = serde_json::from_str::<Value>(&line?).unwrap_or(Value::Null);
            let responses = crate::language::with_locale(body["locale"].as_str(), async {
                self.dispatch(&body)
                    .await
                    .unwrap_or_else(|_| vec![error("storage_error", Msg::QueueError.text())])
            })
            .await;
            for response in responses {
                timeout(idle, frames.send(response.to_string())).await??;
            }
        }
        Ok(())
    }
}

pub(crate) fn read_config(config: impl AsRef<Path>) -> Result<Config> {
    let contents = fs::read_to_string(config).context(Msg::ConfigRead.text())?;
    let mut cfg: Config =
        toml::from_str(&contents).map_err(|_| anyhow::anyhow!(Msg::ConfigInvalid.text()))?;
    cfg.token_file = expand(&cfg.token_file)?;
    Ok(cfg)
}

fn settings(config: &str) -> Result<(String, String, PathBuf)> {
    let cfg = read_config(config)?;
    let token = read_token(&cfg.token_file).context(Msg::DeviceKeyRead.text())?;
    crate::enroll::check_binding(&cfg.token_file, &cfg.server, &token)?;
    let path = cfg.socket_path()?;
    Ok((cfg.server, token, path))
}

pub async fn recover(config: &str) -> Result<()> {
    let (server, token, path) = settings(config)?;
    let _lock = lock_directory(&path)?;
    let db_path = path
        .parent()
        .context(Msg::SocketPath.text())?
        .join("inbox.sqlite3");
    let meta = fs::symlink_metadata(&db_path)?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o777 == 0o600,
        Msg::RecoveryPermissions.text()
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
    let files = Files::start(db.clone(), remote.clone()).await?;
    let bridge = Arc::new(Bridge { db, remote, files });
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
