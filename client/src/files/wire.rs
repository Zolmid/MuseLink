//! Signed commands on the metadata channel. A separate HTTP client sends
//! only presigned requests to R2. Never persist URLs or return them to MCP.
use super::*;
use reqwest::{
    Response, Url,
    header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderMap, RANGE, RETRY_AFTER},
};
use std::{collections::HashMap, io::SeekFrom, os::unix::fs::FileExt};
use tokio::{
    fs::File,
    io::{AsyncSeekExt, AsyncWriteExt},
};

pub(crate) fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let v = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(n) = v.parse::<u64>() {
        return Some(n);
    }
    let dt = httpdate::parse_http_date(v).ok()?;
    Some(
        dt.duration_since(SystemTime::now())
            .unwrap_or_default()
            .as_secs()
            .saturating_add(1),
    )
}

fn network(err: reqwest::Error) -> Fault {
    Fault::retry(
        if err.is_timeout() {
            "timeout"
        } else {
            "network"
        },
        None,
    )
}

impl Limits {
    pub(super) fn accepts(&self, size: u64) -> bool {
        size <= self.max_file_size_bytes
            && size.div_ceil(self.chunk_size_bytes).max(1) <= u64::from(self.max_parts)
    }
}

pub(super) struct SignedPart {
    pub number: u32,
    pub offset: u64,
    pub length: u64,
    url: Url,
    expires: u64,
}

fn endpoint(input: &str, local: bool) -> Transfer<Url> {
    let url = Url::parse(input).map_err(|_| protocol())?;
    let host = url.host_str().ok_or_else(protocol)?;
    let object_store = url.scheme() == "https"
        && url.port().is_none()
        && host.ends_with(".r2.cloudflarestorage.com")
        && !host.starts_with('.');
    let fixture = local
        && url.scheme() == "http"
        && matches!(host, "127.0.0.1" | "[::1]" | "localhost")
        && url.port().is_some();
    if !(object_store || fixture)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Fault::new("invalid_storage_url"));
    }
    Ok(url)
}

async fn response(response: Response, expiry: u64) -> Transfer<Response> {
    let code = response.status().as_u16();
    match code {
        200..=299 => Ok(response),
        408 | 429 | 500..=599 => Err(Fault::retry(
            match code {
                429 => "rate_limited",
                408 => "timeout",
                _ => "storage_unavailable",
            },
            retry_after(response.headers()),
        )),
        401 | 403 if now() >= expiry => Err(Fault::new("url_expired")),
        401 | 403 => Err(Fault::new("forbidden")),
        404 | 410 => Err(Fault::new("file_unavailable")),
        _ => Err(Fault::new("storage_rejected")),
    }
}

impl Task {
    pub(super) fn count(&self) -> Transfer<u32> {
        if self.chunk_size_bytes == 0 {
            return Err(protocol());
        }
        u32::try_from(
            self.size
                .div_ceil(self.chunk_size_bytes)
                .max(u64::from(self.direction == Direction::Upload)),
        )
        .map_err(|_| protocol())
    }

    pub(super) fn range(&self, n: u32) -> Transfer<(u64, u64)> {
        if n == 0 || n > self.count()? {
            return Err(protocol());
        }
        let offset = u64::from(n - 1) * self.chunk_size_bytes;
        Ok((offset, (self.size - offset).min(self.chunk_size_bytes)))
    }
}

impl Files {
    pub(super) async fn control(&self, body: Value) -> Transfer<Value> {
        let v = self.remote.send(&body).await.map_err(|err| {
            if let Some(e) = err.downcast_ref::<reqwest::Error>() {
                match e.status().map(|s| s.as_u16()) {
                    Some(401 | 403) => Fault::new("forbidden"),
                    Some(408 | 429 | 500..=599) => Fault::retry("service_unavailable", None),
                    Some(_) => Fault::new("rejected"),
                    None => Fault::retry(if e.is_timeout() { "timeout" } else { "network" }, None),
                }
            } else {
                protocol()
            }
        })?;
        if v["op"] == "error" {
            let code = v["code"]
                .as_str()
                .filter(|s| valid_id(s))
                .unwrap_or("rejected");
            return Err(match code {
                "storage_unavailable"
                | "rate_limited"
                | "offline"
                | "service_unavailable"
                | "timeout"
                | "busy" => Fault::retry(code, v["retry_after"].as_u64()),
                _ => Fault::new(code),
            });
        }
        if v["op"] != body["op"] {
            return Err(protocol());
        }
        Ok(v)
    }

    pub(super) async fn limits(&self) -> Transfer<(Limits, Value)> {
        let mut reply = self.control(json!({"op":"file_limits"})).await?;
        let raw = reply["file_limits"].take();
        let mut l: Limits = serde_json::from_value(raw.clone()).map_err(|_| protocol())?;
        if l.max_file_size_bytes == 0
            || l.chunk_size_bytes == 0
            || l.max_parts == 0
            || l.max_upload_concurrency == 0
            || l.max_download_concurrency == 0
        {
            return Err(protocol());
        }
        l.max_upload_concurrency = l.max_upload_concurrency.min(8);
        l.max_download_concurrency = l.max_download_concurrency.min(8);
        Ok((l, raw))
    }

    pub(super) async fn urls(&self, t: &Task, numbers: &[u32]) -> Transfer<Vec<SignedPart>> {
        let body = match t.direction {
            Direction::Upload => json!({"op":"file_sign","upload_id":t.upload_id,"parts":numbers}),
            Direction::Download => json!({"op":"file_get","file_ref":t.file_ref,"parts":numbers}),
        };
        let v = self.control(body).await?;
        let expires = v["expires_at"].as_u64().ok_or_else(protocol)?;
        if expires > now().saturating_add(900 + 30) {
            return Err(protocol());
        }
        let mut urls = HashMap::new();
        for item in v["urls"].as_array().ok_or_else(protocol)? {
            let n = item["part_number"]
                .as_u64()
                .and_then(|x| u32::try_from(x).ok())
                .ok_or_else(protocol)?;
            let url = endpoint(
                item["url"].as_str().ok_or_else(protocol)?,
                self.remote.is_local(),
            )?;
            if urls.insert(n, url).is_some() {
                return Err(protocol());
            }
        }
        if urls.len() != numbers.len() {
            return Err(protocol());
        }
        numbers
            .iter()
            .map(|&number| {
                let (offset, length) = t.range(number)?;
                Ok(SignedPart {
                    number,
                    offset,
                    length,
                    url: urls.remove(&number).ok_or_else(protocol)?,
                    expires,
                })
            })
            .collect()
    }

    pub(super) async fn part(&self, t: &Task, part: SignedPart, path: &Path) -> Transfer<String> {
        if now() >= part.expires {
            return Err(Fault::new("url_expired"));
        }
        match t.direction {
            Direction::Upload => {
                // Read directly into the HTTP body, without a second per-part
                // buffer in the async file adapter.
                let path = path.to_owned();
                let source_stamp = t.source_stamp.clone();
                let len = usize::try_from(part.length).map_err(|_| protocol())?;
                let bytes = tokio::task::spawn_blocking(move || -> Transfer<Vec<u8>> {
                    let f = std::fs::File::open(path)?;
                    if stamp(&f.metadata()?) != source_stamp {
                        return Err(Fault::new("source_changed"));
                    }
                    let mut bytes = Vec::new();
                    bytes
                        .try_reserve_exact(len)
                        .map_err(|_| Fault::new("allocation_failed"))?;
                    bytes.resize(len, 0);
                    f.read_exact_at(&mut bytes, part.offset)?;
                    if stamp(&f.metadata()?) != source_stamp {
                        return Err(Fault::new("source_changed"));
                    }
                    Ok(bytes)
                })
                .await
                .map_err(|_| Fault::new("local_io"))??;
                if now() >= part.expires {
                    return Err(Fault::new("url_expired"));
                }
                let res = self
                    .bytes
                    .put(part.url)
                    .header(CONTENT_LENGTH, part.length)
                    .body(bytes)
                    .send()
                    .await
                    .map_err(network)?;
                let res = response(res, part.expires).await?;
                let etag = res
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .filter(|s| !s.is_empty() && s.len() <= 512)
                    .ok_or_else(protocol)?;
                Ok(etag.into())
            }
            Direction::Download => {
                let end = part.offset + part.length - 1;
                let range = format!("{}-{end}", part.offset);
                let res = self
                    .bytes
                    .get(part.url)
                    .header(RANGE, format!("bytes={range}"))
                    .send()
                    .await
                    .map_err(network)?;
                let mut res = response(res, part.expires).await?;
                let expected = format!("bytes {range}/{}", t.size);
                if res.status().as_u16() != 206
                    || res
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|h| h.to_str().ok())
                        != Some(&expected)
                    || res.content_length().is_some_and(|n| n != part.length)
                {
                    return Err(Fault::new("invalid_range"));
                }
                let mut out = File::options().write(true).open(path).await?;
                out.seek(SeekFrom::Start(part.offset)).await?;
                let mut remaining = part.length;
                while let Some(piece) = res.chunk().await.map_err(network)? {
                    remaining = remaining
                        .checked_sub(piece.len() as u64)
                        .ok_or_else(|| Fault::new("invalid_range"))?;
                    out.write_all(&piece).await?;
                }
                if remaining != 0 {
                    return Err(Fault::retry("incomplete_range", None));
                }
                out.flush().await?;
                out.sync_data().await?;
                Ok("synced".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn storage_hosts_and_ranges() -> Result<()> {
        assert!(endpoint("https://a.r2.cloudflarestorage.com/files/test", false).is_ok());
        assert!(endpoint("https://other.example/a.r2.cloudflarestorage.com", false).is_err());
        assert!(endpoint("http://127.0.0.1:4000/a", false).is_err());
        assert!(endpoint("http://127.0.0.1:4000/a", true).is_ok());
        let task = Task {
            size: 15 * 1024 * 1024 * 1024 + 1,
            chunk_size_bytes: 8 * 1024 * 1024,
            ..Task::default()
        };
        assert_eq!(task.count()?, 1921);
        assert_eq!(task.range(1921)?, (15 * 1024 * 1024 * 1024, 1));
        assert!(task.range(1922).is_err());
        assert!(task.range(0).is_err());
        Ok(())
    }
    #[test]
    fn parses_seconds_and_http_date_retry_after() -> Result<()> {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "31".parse()?);
        assert_eq!(retry_after(&headers), Some(31));
        headers.insert(
            RETRY_AFTER,
            httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60)).parse()?,
        );
        assert!((59..=61).contains(&retry_after(&headers).unwrap()));
        Ok(())
    }
}
