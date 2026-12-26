//! Shared HTTP transport defaults and bounded control-plane reads.
use crate::messages::Msg;
use anyhow::{Result, ensure};
use reqwest::{
    Client, ClientBuilder, Response,
    header::{HeaderMap, RETRY_AFTER},
};
use std::time::{Duration, SystemTime};

pub(crate) fn client(timeout: Duration) -> ClientBuilder {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(timeout)
}

pub(crate) async fn read_body(
    mut response: Response,
    limit: usize,
    oversized: Msg,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= limit - bytes.len(), oversized.text());
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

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

#[cfg(test)]
mod tests {
    use super::*;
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
