//! Stream from the source, or into one sparse private file. Part receipts
//! become durable only after R2 confirms an upload or a range is synced.
use super::*;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    collections::{HashMap, VecDeque},
    io::ErrorKind,
    os::unix::fs::PermissionsExt,
};
use tokio::{
    fs::{self, File},
    io::AsyncReadExt,
    time::{Instant, sleep, sleep_until},
};

fn detect(b: &[u8]) -> &'static str {
    match b {
        [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'A',
            b'V',
            b'E',
            ..,
        ] => "audio/wav",
        [b'%', b'P', b'D', b'F', b'-', ..] => "application/pdf",
        [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] | [b'P', b'K', 7, 8, ..] => {
            "application/zip"
        }
        [0x1f, 0x8b, ..] => "application/gzip",
        [b'I', b'D', b'3', ..] => "audio/mpeg",
        [b'O', b'g', b'g', b'S', ..] => "audio/ogg",
        [b'f', b'L', b'a', b'C', ..] => "audio/flac",
        [
            _,
            _,
            _,
            _,
            b'f',
            b't',
            b'y',
            b'p',
            b'a',
            b'v',
            b'i',
            b'f',
            ..,
        ] => "image/avif",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "video/mp4",
        _ => "application/octet-stream",
    }
}

pub(super) async fn hash(path: &Path) -> Transfer<(String, String)> {
    let mut f = File::open(path).await?;
    let before = f.metadata().await?;
    if !before.is_file() {
        return Err(Fault::new("invalid_source"));
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut digest = Sha256::new();
    let mut mime = detect(&[]);
    let mut total = 0;
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if total == 0 {
            mime = detect(&buf[..n]);
        }
        digest.update(&buf[..n]);
        total += n as u64;
    }
    if total != before.len() || stamp(&before) != stamp(&f.metadata().await?) {
        return Err(Fault::new("source_changed"));
    }
    Ok((hex::encode(digest.finalize()), mime.to_owned()))
}

// One controller per transfer direction. It samples confirmed bytes over wall
// time, so the overlapping time of parallel requests is not counted twice.
struct Window {
    start: Instant,
    successes: usize,
    bytes: u64,
    baseline: Option<f64>,
    max: usize,
}

impl Window {
    fn new(max: usize) -> Self {
        Self {
            start: Instant::now(),
            successes: 0,
            bytes: 0,
            baseline: None,
            max,
        }
    }
    fn sample(&mut self, parallel: &mut usize, bytes: Option<u64>, at: Instant) {
        let elapsed = at.duration_since(self.start).as_secs_f64().max(0.001);
        if let Some(bytes) = bytes {
            self.successes += 1;
            self.bytes += bytes;
            if self.successes < *parallel && elapsed < 1.0 {
                return;
            }
            let rate = self.bytes as f64 / elapsed;
            if self.baseline.is_none_or(|previous| rate > previous) {
                *parallel = (*parallel + 1).min(self.max);
            } else {
                *parallel = (*parallel / 2).max(1);
            }
            self.baseline = Some(rate);
        } else {
            // A loss ends the window early. Existing requests keep their slots.
            *parallel = (*parallel / 2).max(1);
            self.baseline = None;
        }
        self.successes = 0;
        self.bytes = 0;
        self.start = at;
    }
}

fn backoff(attempt: u32, limits: &Limits, after: Option<u64>) -> Duration {
    let cap = limits.retry_cap_ms.clamp(1, 60_000);
    let target = limits
        .retry_base_ms
        .max(1)
        .saturating_mul(1u64 << attempt.saturating_sub(1).min(30))
        .min(cap);
    let mut rand = [0; 8];
    let _ = getrandom::fill(&mut rand);
    let jitter = u64::from_le_bytes(rand) % (target / 2 + 1);
    Duration::from_millis((target - target / 4 + jitter).min(cap))
        .max(Duration::from_secs(after.unwrap_or(0).min(86400)))
}

fn clear_session(t: &mut Task) {
    t.generation += 1;
    t.upload_id.clear();
    t.starting = false;
    t.expires_at = 0;
    t.status = "queued".into();
    t.reset_errors();
}

impl Files {
    pub(super) async fn worker(&self, direction: Direction) {
        loop {
            let delay = match self.next(direction).await {
                Ok((Some(mut task), _)) => {
                    let result = if task.status == "cancelling" {
                        self.abort(&mut task).await
                    } else {
                        self.execute(&mut task).await
                    };
                    match result {
                        Err(e) if e.code != "cancelled" => {
                            if self.stopped(&mut task, e).await.is_err() {
                                2
                            } else {
                                0
                            }
                        }
                        _ => 0,
                    }
                }
                Ok((None, n)) => n,
                Err(_) => 2,
            };
            if delay > 0 {
                tokio::select! {
                    _=self.signal(direction).notified()=>{},
                    _=sleep(Duration::from_secs(delay.min(3600)))=>{}
                }
            }
        }
    }

    async fn stopped(&self, t: &mut Task, e: Fault) -> Transfer<()> {
        if t.cancel_pending {
            // Retrying this task must never resume an upload the caller cancelled.
            if e.retryable && t.pauses < 8 {
                t.pauses += 1;
                t.retry_at = now() + e.retry_after.unwrap_or(30).clamp(1, 86400);
            } else {
                t.status = "failed".into();
                t.retry_at = 0;
            }
        } else if e.code == "upload_expired" && t.generation < 3 {
            self.clear_parts(t).await?;
            clear_session(t);
            return self.save(t).await;
        } else if e.retryable && t.pauses < if e.part.is_some() { 1 } else { 8 } {
            t.pauses += 1;
            t.status = "paused".into();
            let delay = if e.part.is_some() {
                60
            } else {
                1u64 << (t.pauses - 1).min(6)
            };
            t.retry_at = now() + e.retry_after.unwrap_or(0).max(delay).min(86400);
        } else {
            t.status = "failed".into();
            t.retry_at = 0;
        }
        t.failed_part = e.part;
        t.error = Some(e.code);
        self.save(t).await
    }

    async fn abort(&self, t: &mut Task) -> Transfer<()> {
        if t.direction == Direction::Upload {
            // If the start reply was lost, replay *that exact operation* before
            // aborting. A queued task which never contacted R2 needs no call.
            if t.starting && t.upload_id.is_empty() {
                match self.start_upload(t).await {
                    Ok(_) => {}
                    Err(e) if matches!(e.code.as_str(), "upload_expired" | "file_unavailable") => {}
                    Err(e) => return Err(e),
                }
            }
            if !t.upload_id.is_empty() {
                let result = self
                    .control(json!({"op":"file_abort","upload_id":t.upload_id,
                    "operation_id":t.operation("abort")}))
                    .await;
                if let Err(e) = result
                    && !matches!(e.code.as_str(), "upload_expired" | "file_unavailable")
                {
                    return Err(e);
                }
            }
        } else if !t.path.as_os_str().is_empty() {
            remove_part(&partial(t)?).await?;
        }
        t.status = "cancelled".into();
        t.cancel_pending = false;
        t.reset_errors();
        self.save(t).await
    }

    async fn execute(&self, t: &mut Task) -> Transfer<()> {
        t.reset_errors();
        let (limits, raw) = self.limits().await?;
        if t.direction == Direction::Upload && !limits.accepts(t.size) {
            t.file_limits = Some(raw);
            return Err(Fault::new("file_too_large"));
        }
        match t.direction {
            Direction::Upload => self.upload(t, &limits).await,
            Direction::Download => self.download(t, &limits).await,
        }
    }

    async fn start_upload(&self, t: &mut Task) -> Transfer<Value> {
        t.starting = true;
        if t.mime == "application/octet-stream" && !t.detected_mime.is_empty() {
            t.mime.clone_from(&t.detected_mime);
        }
        self.save(t).await?;
        let result = self
            .control(
                json!({"op":"file_start","operation_id":t.operation("start"),
            "group_id":t.group_id,"sha256":t.sha256,"size":t.size,
            "name":t.name,"mime":t.mime,"detected_mime":t.detected_mime}),
            )
            .await
            .inspect_err(|e| {
                if !e.retryable {
                    t.starting = false;
                }
            })?;
        t.starting = false;
        if result.get("file").is_none() {
            t.upload_id = result["upload_id"]
                .as_str()
                .filter(|id| valid_id(id))
                .ok_or_else(protocol)?
                .to_owned();
            t.expires_at = result["expires_at"].as_u64().ok_or_else(protocol)?;
            t.chunk_size_bytes = result["chunk_size_bytes"].as_u64().ok_or_else(protocol)?;
        }
        self.save(t).await?;
        Ok(result)
    }

    async fn upload(&self, t: &mut Task, l: &Limits) -> Transfer<()> {
        let path = t.path.clone();
        if t.sha256.is_empty() {
            t.status = "hashing".into();
            self.save(t).await?;
            (t.sha256, t.detected_mime) = hash(&path).await?;
        }
        t.status = "uploading".into();
        t.concurrency = t.concurrency.clamp(1, l.max_upload_concurrency);
        self.save(t).await?;
        if t.upload_id.is_empty() {
            if stamp(&fs::metadata(&path).await?) != t.source_stamp {
                return Err(Fault::new("source_changed"));
            }
            let reply = self.start_upload(t).await?;
            if let Some(file) = reply.get("file") {
                return self.finish(t, file).await;
            }
        }
        let mut reply = self
            .control(json!({"op":"file_parts","upload_id":t.upload_id}))
            .await?;
        if let Some(file) = reply.get("file") {
            return self.finish(t, file).await;
        }
        if reply["status"] != "verifying" && reply["status"] != "uploaded" {
            if reply["chunk_size_bytes"].as_u64() != Some(t.chunk_size_bytes)
                || t.count()? > l.max_parts
            {
                return Err(protocol());
            }
            let mut parts = vec![];
            for item in reply["parts"].as_array().ok_or_else(protocol)? {
                let n = item["part_number"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(protocol)?;
                let tag = item["etag"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(protocol)?;
                parts.push((n, t.range(n)?.1, tag.into()));
            }
            let known = self.parts(t, Some(parts)).await?;
            self.transfer(t, l, &path, known, l.max_upload_concurrency)
                .await?;
            if stamp(&fs::metadata(&path).await?) != t.source_stamp {
                return Err(Fault::new("source_changed"));
            }
        }
        if reply["status"] != "verifying" {
            t.status = "verifying".into();
            self.save(t).await?;
            reply = self
                .control(json!({"op":"file_complete","upload_id":t.upload_id,
                "operation_id":t.operation("complete")}))
                .await?;
        }
        if reply["status"] == "verifying" {
            t.status = "verifying".into();
            t.retry_at = now() + 2;
            return self.save(t).await;
        }
        self.finish(t, &reply["file"]).await
    }

    async fn finish(&self, t: &mut Task, file: &Value) -> Transfer<()> {
        if file["sha256"] != t.sha256 || file["size"] != t.size {
            return Err(Fault::new("hash_mismatch"));
        }
        if file["group_id"] != t.group_id {
            return Err(protocol());
        }
        t.file_ref = file["file_ref"]
            .as_str()
            .filter(|s| valid_ref(s))
            .ok_or_else(protocol)?
            .into();
        t.file = Some(file.clone());
        t.status = "done".into();
        t.reset_errors();
        self.save(t).await
    }

    async fn download_info(&self, t: &Task) -> Transfer<Value> {
        let info = self
            .control(json!({"op":"file_info","file_ref":t.file_ref}))
            .await?;
        if info["file"]["file_ref"] != t.file_ref {
            return Err(protocol());
        }
        Ok(info)
    }

    async fn download(&self, t: &mut Task, l: &Limits) -> Transfer<()> {
        let info = self.download_info(t).await?;
        let file = &info["file"];
        let sha = file["sha256"]
            .as_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(protocol)?;
        let size = file["size"].as_u64().ok_or_else(protocol)?;
        let chunk = info["chunk_size_bytes"]
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or_else(protocol)?;
        let group = file["group_id"]
            .as_str()
            .filter(|s| valid_id(s))
            .ok_or_else(protocol)?;
        if !t.sha256.is_empty()
            && (t.sha256 != sha
                || t.size != size
                || t.group_id != group
                || t.chunk_size_bytes != chunk)
        {
            return Err(Fault::new("file_changed"));
        }
        t.status = "downloading".into();
        t.name = filename(file["name"].as_str().ok_or_else(protocol)?)?;
        t.size = size;
        t.sha256 = sha.into();
        t.group_id = group.into();
        t.concurrency = t.concurrency.clamp(1, l.max_download_concurrency);
        t.chunk_size_bytes = chunk;
        if t.count()? > l.max_parts {
            return Err(protocol());
        }
        let dir = self
            .download_root
            .as_ref()
            .ok_or_else(|| Fault::new("invalid_destination"))?
            .join(&t.file_ref);
        private_dir(&dir).await?;
        t.path = dir.join(&t.name);
        self.save(t).await?;
        let tmp = partial(t)?;
        if existing(&t.path).await? {
            let (actual, mime) = hash(&t.path).await?;
            if actual == sha {
                t.detected_mime = mime;
                return self.finish(t, file).await;
            }
        }
        if !existing(&tmp).await? {
            self.clear_parts(t).await?;
            let f = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .await?;
            f.set_len(size).await?;
            f.sync_all().await?;
        } else if fs::metadata(&tmp).await?.len() != size {
            remove_part(&tmp).await?;
            self.clear_parts(t).await?;
            return Err(Fault::new("partial_changed"));
        }
        let known = self.parts(t, None).await?;
        self.transfer(t, l, &tmp, known, l.max_download_concurrency)
            .await?;
        t.status = "verifying".into();
        self.save(t).await?;
        let (actual, mime) = hash(&tmp).await?;
        if actual != sha {
            remove_part(&tmp).await?;
            self.clear_parts(t).await?;
            return Err(Fault::new("hash_mismatch"));
        }
        t.detected_mime = mime;
        // A member may leave while the final batch is in flight.
        let current = self.download_info(t).await?;
        if current["file"]["sha256"] != sha
            || current["file"]["group_id"] != group
            || current["file"]["size"] != size
        {
            return Err(protocol());
        }
        if self.cancelled(t).await? {
            return Err(Fault::new("cancelled"));
        }
        fs::rename(&tmp, &t.path).await?;
        File::open(&dir).await?.sync_all().await?;
        self.finish(t, &current["file"]).await
    }

    async fn transfer(
        &self,
        t: &mut Task,
        l: &Limits,
        path: &Path,
        known: HashMap<u32, (bool, u32)>,
        max: usize,
    ) -> Transfer<()> {
        let mut ready = VecDeque::new();
        for n in 1..=t.count()? {
            let (done, retries) = known.get(&n).copied().unwrap_or_default();
            if !done {
                ready.push_back((n, retries, 0u8))
            }
        }
        let mut waiting = Vec::new();
        let mut throttle_until = Instant::now();
        let mut window = Window::new(max);
        let job = t.clone();
        let source = &job;
        let mut flight = FuturesUnordered::new();
        while !ready.is_empty() || !waiting.is_empty() || !flight.is_empty() {
            if self.cancelled(t).await? {
                return Err(Fault::new("cancelled"));
            }
            let now = Instant::now();
            waiting.retain(|&(time, item)| {
                if time <= now {
                    ready.push_front(item);
                    false
                } else {
                    true
                }
            });
            let slots = if now < throttle_until {
                0
            } else {
                t.retry_at = 0;
                t.concurrency.saturating_sub(flight.len()).min(ready.len())
            };
            if slots != 0 {
                let batch: Vec<_> = ready.drain(..slots).collect();
                let numbers: Vec<_> = batch.iter().map(|&(n, _, _)| n).collect();
                let urls = self.urls(t, &numbers).await?;
                for (url, (_, attempt, renewals)) in urls.into_iter().zip(batch) {
                    let n = url.number;
                    let len = url.length;
                    flight.push(async move {
                        (
                            n,
                            len,
                            attempt,
                            renewals,
                            self.part(source, url, path).await,
                        )
                    });
                }
            }
            let deadline = if now < throttle_until {
                Some(throttle_until)
            } else {
                waiting.iter().map(|(d, _)| *d).min()
            };
            let available = deadline.is_some() && flight.len() < t.concurrency;
            let (n, bytes, attempt, refresh, result) = tokio::select! {
                Some(finished)=flight.next(),if !flight.is_empty()=>finished,
                _=sleep_until(deadline.unwrap_or(now)),if available=>continue,
                _=self.signal(t.direction).notified()=>continue,
            };
            match result {
                Ok(etag) => {
                    self.checkpoint(t, n, bytes, Some(etag), attempt).await?;
                    window.sample(&mut t.concurrency, Some(bytes), Instant::now());
                    self.save(t).await?;
                }
                Err(e) if e.code == "url_expired" && refresh < 3 => {
                    ready.push_front((n, attempt, refresh + 1));
                }
                Err(mut e) => {
                    e.part = Some(n);
                    if !e.retryable {
                        return Err(e);
                    }
                    window.sample(&mut t.concurrency, None, Instant::now());
                    if attempt >= l.max_retries {
                        self.checkpoint(t, n, 0, None, 0).await?;
                        return Err(e);
                    }
                    t.retries = t.retries.saturating_add(1);
                    if let Some(after) = e.retry_after.filter(|&n| n > 0) {
                        let after = after.min(86_400);
                        throttle_until =
                            throttle_until.max(Instant::now() + Duration::from_secs(after));
                        t.retry_at = t.retry_at.max(super::now() + after);
                    }
                    self.checkpoint(t, n, 0, None, attempt + 1).await?;
                    self.save(t).await?;
                    let delay = backoff(attempt + 1, l, e.retry_after);
                    waiting.push((Instant::now() + delay, (n, attempt + 1, 0)));
                }
            }
        }
        Ok(())
    }
}

fn partial(t: &Task) -> Transfer<PathBuf> {
    let name = format!(".{}.part", t.task_id);
    if name == t.name {
        return Err(Fault::new("invalid_filename"));
    }
    Ok(t.path.parent().ok_or_else(protocol)?.join(name))
}
async fn existing(path: &Path) -> Transfer<bool> {
    match fs::symlink_metadata(path).await {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err(Fault::new("invalid_destination")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
async fn private_dir(dir: &Path) -> Transfer<()> {
    for path in [dir.parent().ok_or_else(protocol)?, dir] {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(path).await?;
        let m = fs::symlink_metadata(path).await?;
        if !m.is_dir() || m.permissions().mode() & 0o077 != 0 {
            return Err(Fault::new("invalid_destination"));
        }
    }
    Ok(())
}
async fn remove_part(path: &Path) -> Transfer<()> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aimd_measures_confirmed_bandwidth_and_backs_off_on_loss() {
        let mut ctrl = Window::new(5);
        let mut parallel = 3;
        let start = ctrl.start;
        ctrl.sample(&mut parallel, Some(100), start + Duration::from_secs(1));
        assert_eq!(parallel, 4);
        ctrl.sample(&mut parallel, Some(300), start + Duration::from_secs(2));
        assert_eq!(parallel, 5);
        ctrl.sample(&mut parallel, Some(400), start + Duration::from_secs(3));
        assert_eq!(parallel, 5);
        ctrl.sample(&mut parallel, Some(320), start + Duration::from_secs(4));
        assert_eq!(parallel, 2);
        for _ in 0..3 {
            ctrl.sample(&mut parallel, None, start + Duration::from_secs(5));
            assert_eq!(parallel, 1);
        }
    }

    #[test]
    fn jitter_is_bounded_and_respects_retry_after() -> Result<()> {
        let limits: Limits =
            serde_json::from_str(include_str!("../../../server/src/file_limits.json"))?;
        for attempt in 1..=8 {
            let raw = (1u64 << (attempt - 1)) * 1000;
            let target = raw.min(60_000);
            let millis = backoff(attempt, &limits, None).as_millis() as u64;
            assert!((target * 3 / 4..=(target * 5 / 4).min(60_000)).contains(&millis));
        }
        assert_eq!(backoff(2, &limits, Some(85)).as_secs(), 85);
        Ok(())
    }
}
