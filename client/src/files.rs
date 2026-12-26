//! Local file control plane. The signed API carries metadata only. The daemon
//! owns both durable transfer queues and sends bytes directly to object storage.
mod store;
mod transfer;
mod wire;

use crate::{
    inbox::Inbox,
    language::tr,
    remote::{Remote, error},
};
use anyhow::Result;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;
pub(crate) use wire::retry_after;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Direction {
    #[default]
    Upload,
    Download,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Task {
    task_id: String,
    direction: Direction,
    status: String,
    waiting: bool,
    group_id: String,
    file_ref: String,
    path: PathBuf,
    name: String,
    mime: String,
    detected_mime: String,
    size: u64,
    sha256: String,
    source_stamp: String,
    chunk_size_bytes: u64,
    generation: u32,
    starting: bool,
    #[serde(default)]
    cancel_pending: bool,
    file_limits: Option<Value>,
    upload_id: String,
    expires_at: u64,
    concurrency: usize,
    retries: u32,
    pauses: u32,
    failed_part: Option<u32>,
    error: Option<String>,
    retry_at: u64,
    file: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct Limits {
    max_file_size_bytes: u64,
    chunk_size_bytes: u64,
    max_parts: u32,
    max_upload_concurrency: usize,
    max_download_concurrency: usize,
    #[serde(default = "default_retries")]
    max_retries: u32,
    #[serde(default = "base_ms")]
    retry_base_ms: u64,
    #[serde(default = "cap_ms")]
    retry_cap_ms: u64,
}
fn default_retries() -> u32 {
    8
}
fn base_ms() -> u64 {
    1000
}
fn cap_ms() -> u64 {
    60_000
}

#[derive(Debug, Clone)]
struct Fault {
    code: String,
    retryable: bool,
    retry_after: Option<u64>,
    part: Option<u32>,
}

type Transfer<T> = std::result::Result<T, Fault>;

impl Fault {
    fn new(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            retryable: false,
            retry_after: None,
            part: None,
        }
    }
    fn retry(code: &str, after: Option<u64>) -> Self {
        Self {
            retryable: true,
            retry_after: after,
            ..Self::new(code)
        }
    }
    fn response(&self) -> Value {
        let mut result = error(
            &self.code,
            match self.code.as_str() {
                "operation_conflict" => tr("Operation ID already used", "操作 ID 已使用"),
                "missing_operation_id" => crate::messages::Msg::MissingOperationId.text(),
                "invalid_source" => tr("Select a readable regular file", "请选择可读的普通文件"),
                "task_not_found" => tr("File task not found", "未找到文件任务"),
                "invalid_state" => tr(
                    "This action is unavailable for the current task state",
                    "当前任务状态不支持此操作",
                ),
                "forbidden" | "revoked" => tr("File access denied", "无文件访问权限"),
                "storage_error" => crate::messages::Msg::QueueError.text(),
                "invalid_request" => crate::messages::Msg::InvalidRequest.text(),
                _ => tr("File transfer unavailable", "文件传输暂不可用"),
            },
        );
        if let Some(delay) = self.retry_after {
            result["retry_after"] = json!(delay);
        }
        result
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code)
    }
}
impl std::error::Error for Fault {}
impl From<anyhow::Error> for Fault {
    fn from(err: anyhow::Error) -> Self {
        err.downcast()
            .unwrap_or_else(|_| Self::new("storage_error"))
    }
}
impl From<std::io::Error> for Fault {
    fn from(_: std::io::Error) -> Self {
        Self::new("local_io")
    }
}

fn invalid() -> Fault {
    Fault::new("invalid_request")
}
fn protocol() -> Fault {
    Fault::new("invalid_file_response")
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn valid_ref(s: &str) -> bool {
    s.strip_prefix("f_").is_some_and(|v| {
        v.len() == 32
            && v.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
fn filename(s: &str) -> Transfer<String> {
    let name = s.rsplit(['/', '\\']).next().unwrap_or_default();
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.chars().any(char::is_control)
    {
        return Err(Fault::new("invalid_filename"));
    }
    Ok(name.into())
}
fn stamp(m: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    )
}

impl Task {
    fn new(direction: Direction, waiting: bool) -> Self {
        Self {
            task_id: format!("task_{}", Uuid::new_v4().simple()),
            direction,
            status: "queued".into(),
            waiting,
            concurrency: 3,
            ..Self::default()
        }
    }
    fn operation(&self, verb: &str) -> String {
        format!("{}_{}_{}", self.task_id, self.generation, verb)
    }
    fn reset_errors(&mut self) {
        self.error = None;
        self.failed_part = None;
        self.retry_at = 0;
    }
}

pub(crate) struct Files {
    db: Inbox,
    remote: Arc<Remote>,
    bytes: Client,
    signals: [Notify; 2],
    hashing: Semaphore,
    download_root: Option<PathBuf>,
}

impl Files {
    async fn open(db: Inbox, remote: Arc<Remote>) -> Result<Self> {
        store::init(&db).await?;
        Ok(Self {
            db,
            remote,
            bytes: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(60))
                .timeout(Duration::from_secs(900))
                .build()?,
            signals: std::array::from_fn(|_| Notify::new()),
            hashing: Semaphore::new(1),
            download_root: std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".local/share/muselink/files")),
        })
    }
    pub(crate) async fn start(db: Inbox, remote: Arc<Remote>) -> Result<Arc<Self>> {
        let files = Arc::new(Self::open(db, remote).await?);
        for direction in [Direction::Upload, Direction::Download] {
            let files = files.clone();
            tokio::spawn(async move {
                files.worker(direction).await;
            });
        }
        Ok(files)
    }
    fn signal(&self, d: Direction) -> &Notify {
        &self.signals[d as usize]
    }
    pub(crate) async fn dispatch(&self, body: &Value) -> Option<Value> {
        let op = body["op"].as_str()?;
        if !matches!(
            op,
            "file_upload" | "file_download" | "file_status" | "file_cancel" | "file_resume"
        ) {
            return None;
        }
        Some(
            self.command(op, body)
                .await
                .unwrap_or_else(|e| e.response()),
        )
    }
    async fn command(&self, op: &str, body: &Value) -> Transfer<Value> {
        let text = |key: &str| body[key].as_str().ok_or_else(invalid);
        let id = |key: &str| text(key).and_then(|s| valid_id(s).then_some(s).ok_or_else(invalid));
        if op == "file_status" {
            let task = if !body["task_id"].is_null() {
                Some(id("task_id")?.to_owned())
            } else {
                None
            };
            return self.status(op, task).await;
        }
        let operation = body["operation_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .ok_or_else(|| Fault::new("missing_operation_id"))?
            .to_owned();
        let mut payload = body.clone();
        if let Some(fields) = payload.as_object_mut() {
            fields.remove("locale");
            if matches!(op, "file_upload" | "file_download") {
                fields.entry("waiting").or_insert(json!(false));
            }
            if op == "file_upload" {
                fields
                    .entry("mime")
                    .or_insert(json!("application/octet-stream"));
            }
        }
        let digest = hex::encode(Sha256::digest(payload.to_string()));
        if let Some(previous) = self.replay(&operation, &digest).await? {
            return self.status(op, Some(previous)).await;
        }
        let waiting = body
            .get("waiting")
            .map(|v| v.as_bool().ok_or_else(invalid))
            .transpose()?
            .unwrap_or(false);
        let mut task = match op {
            "file_upload" => {
                let mut t = Task::new(Direction::Upload, waiting);
                t.group_id = id("group_id")?.to_owned();
                t.path = crate::daemon::expand(Path::new(text("path")?))?;
                if !t.path.is_absolute() {
                    return Err(Fault::new("invalid_source"));
                }
                t.name = filename(
                    t.path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .ok_or_else(invalid)?,
                )?;
                t.mime = match body.get("mime") {
                    None => "application/octet-stream",
                    Some(v) => v
                        .as_str()
                        .filter(|s| {
                            !s.is_empty() && s.len() <= 255 && !s.chars().any(char::is_control)
                        })
                        .ok_or_else(invalid)?,
                }
                .to_owned();
                let meta = tokio::fs::metadata(&t.path)
                    .await
                    .map_err(|_| Fault::new("invalid_source"))?;
                if !meta.is_file() {
                    return Err(Fault::new("invalid_source"));
                }
                t.size = meta.len();
                t.source_stamp = stamp(&meta);
                // Validate the advertised limit before hashing or allocating a session.
                // A network outage can defer this preflight to the durable queue.
                match self.limits().await {
                    Ok((limits, raw)) => {
                        if !limits.accepts(t.size) {
                            let maximum = limits.max_file_size_bytes;
                            let message = if crate::language::tag() == "zh-CN" {
                                format!("文件上限为 {maximum} 字节")
                            } else {
                                format!("File limit is {maximum} bytes")
                            };
                            return Ok(
                                json!({"op":"error","code":"file_too_large","message":message,"file_limits":raw}),
                            );
                        }
                        t.chunk_size_bytes = limits.chunk_size_bytes;
                        t.concurrency = t.concurrency.min(limits.max_upload_concurrency);
                    }
                    Err(e) if e.retryable => {
                        t.status = "paused".into();
                        t.retry_at = now() + e.retry_after.unwrap_or(1).clamp(1, 86400);
                        t.error = Some(e.code);
                    }
                    Err(e) => return Err(e),
                }
                // Bound the time spent by the control call. A longer local scan
                // continues on the queue worker, never on a Muse turn.
                if t.status == "queued"
                    && let Ok(_permit) = self.hashing.try_acquire()
                    && let Ok(sha) =
                        tokio::time::timeout(Duration::from_secs(2), transfer::hash(&t.path)).await
                {
                    (t.sha256, t.detected_mime) = sha?;
                }
                t
            }
            "file_download" => {
                let mut t = Task::new(Direction::Download, waiting);
                t.file_ref = id("file_ref")?.to_owned();
                if !valid_ref(&t.file_ref) {
                    return Err(invalid());
                }
                t
            }
            _ => Task {
                task_id: id("task_id")?.to_owned(),
                ..Task::default()
            },
        };
        self.record(op, &mut task, operation, digest).await?;
        self.signal(task.direction).notify_one();
        self.status(op, Some(task.task_id)).await
    }
}
