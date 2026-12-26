//! Private R2 multipart operations. A Worker signs bounded transfers, but
//! never fetches an object body. Only metadata and S3 control XML pass here.
mod sign;
#[cfg(test)]
mod tests;
mod xml;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sign::{Fields, Signer};
use worker::{
    CacheMode, Env, Error, Fetch, Method, Request, RequestInit, RequestRedirect, Response, Result,
    Url, url::Host,
};

fn invalid() -> Error {
    Error::RustError("Invalid object storage request or response".into())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 4096 && id.bytes().all(|b| b.is_ascii_graphic())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Part {
    #[serde(rename(deserialize = "PartNumber"))]
    pub part_number: u32,
    #[serde(rename(deserialize = "ETag"))]
    pub etag: String,
    #[serde(rename(deserialize = "Size"))]
    pub size: u64,
}

impl Part {
    fn valid(&self) -> bool {
        (1..=10_000).contains(&self.part_number) && valid_id(&self.etag)
    }
}

pub(crate) struct Store {
    endpoint: String,
    host: String,
    bucket: String,
    signer: Signer,
}

fn endpoint(value: &str, bucket: &str) -> Result<(String, String, bool)> {
    let url = Url::parse(value).map_err(|_| invalid())?;
    let origin = url.origin().ascii_serialization();
    if !(value == origin || value == format!("{origin}/"))
        || !(3..=63).contains(&bucket.len())
        || bucket.starts_with('-')
        || bucket.ends_with('-')
        || !bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(invalid());
    }
    let local = match (url.scheme(), url.host(), url.port()) {
        ("http", Some(Host::Ipv4(ip)), Some(1..)) if ip.is_loopback() => true,
        ("http", Some(Host::Ipv6(ip)), Some(1..)) if ip.is_loopback() => true,
        ("https", Some(Host::Domain(name)), None) => {
            let (id, suffix) = name.split_once('.').ok_or_else(invalid)?;
            if id.len() != 32
                || !id.bytes().all(|b| b.is_ascii_hexdigit())
                || !matches!(
                    suffix,
                    "r2.cloudflarestorage.com"
                        | "eu.r2.cloudflarestorage.com"
                        | "us.r2.cloudflarestorage.com"
                        | "fedramp.r2.cloudflarestorage.com"
                )
            {
                return Err(invalid());
            }
            false
        }
        _ => return Err(invalid()),
    };
    Ok((
        origin,
        url[worker::url::Position::BeforeHost..worker::url::Position::AfterPort].into(),
        local,
    ))
}

async fn metadata(mut response: Response) -> Result<String> {
    if response.status_code() != 200 {
        return Err(http_error(&response));
    }
    let mut bytes = Vec::new();
    let mut stream = response.stream()?;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| invalid())?;
        // A single page contains at most 1000 parts. No object body should
        // ever be buffered, even if the endpoint returns an unexpected reply.
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| invalid())
}

fn http_error(response: &Response) -> Error {
    Error::RustError(format!("R2 HTTP {}", response.status_code()))
}

impl Store {
    pub(crate) fn new(env: &Env) -> Result<Self> {
        let bucket = env.var("R2_BUCKET")?.to_string();
        let (endpoint, host, local) = endpoint(&env.var("R2_ENDPOINT")?.to_string(), &bucket)?;
        let signer = if local {
            // Numeric HTTP loopback tests never request real service secrets.
            Signer::now("muselink-test".into(), "muselink-test-secret")?
        } else {
            let access = env.secret("R2_ACCESS_KEY_ID")?.to_string();
            let secret = env.secret("R2_SECRET_ACCESS_KEY")?.to_string();
            if !valid_id(&access) || secret.is_empty() {
                return Err(invalid());
            }
            Signer::now(access, &secret)?
        };
        Ok(Self {
            endpoint,
            host,
            bucket,
            signer,
        })
    }

    fn path(&self, key: &str) -> Result<String> {
        if key.len() > 1024
            || key.split('/').any(|s| {
                matches!(s, "" | "." | "..")
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
        {
            return Err(invalid());
        }
        Ok(format!("/{}/{key}", self.bucket))
    }

    fn sign_control(
        &self,
        method: &Method,
        key: &str,
        params: Fields<'_>,
        body: &str,
    ) -> Result<sign::Signed> {
        let mut headers = Fields::from([("host", self.host.clone())]);
        if !body.is_empty() {
            headers.insert("content-type", "application/xml".into());
            // Completion is our only operation with a body. Multiple uploads
            // for the same digest must not replace an already committed file.
            headers.insert("if-none-match", "*".into());
        }
        self.signer
            .sign(method, &self.path(key)?, params, headers, body, None)
    }

    async fn control(
        &self,
        method: Method,
        key: &str,
        params: Fields<'_>,
        body: &str,
    ) -> Result<Response> {
        let signed = self.sign_control(&method, key, params, body)?;
        let mut init = RequestInit::new();
        // This Worker's compatibility date supports manual redirects. A
        // redirect fails our status checks and is never followed with a proof.
        init.with_method(method)
            .with_redirect(RequestRedirect::Manual)
            .with_cache(CacheMode::NoStore);
        for (name, value) in signed.headers {
            if name != "host" {
                init.headers.set(name, &value)?
            }
        }
        if !body.is_empty() {
            init.with_body(Some(body.into()));
        }
        let request = Request::new_with_init(&format!("{}{}", self.endpoint, signed.uri), &init)?;
        Fetch::Request(request)
            .send()
            .await
            .map_err(|_| Error::RustError("R2 unavailable".into()))
    }

    pub(crate) async fn create(&self, key: &str) -> Result<String> {
        let params = Fields::from([("uploads", String::new())]);
        let response = self.control(Method::Post, key, params, "").await?;
        xml::created(&metadata(response).await?)
    }

    pub(crate) async fn parts(&self, key: &str, id: &str) -> Result<Vec<Part>> {
        let mut received = Vec::new();
        let mut marker = None;
        loop {
            let mut params = Self::upload(id)?;
            if let Some(part) = marker {
                params.insert("part-number-marker", format!("{part}"));
            }
            let response = self.control(Method::Get, key, params, "").await?;
            marker = xml::append(&metadata(response).await?, &mut received)?;
            if marker.is_none() {
                return Ok(received);
            }
        }
    }

    fn upload(id: &str) -> Result<Fields<'static>> {
        if !valid_id(id) {
            return Err(invalid());
        }
        Ok(Fields::from([("uploadId", id.into())]))
    }

    pub(crate) fn put_url(
        &self,
        key: &str,
        id: &str,
        number: u32,
        size: u64,
        ttl: u32,
    ) -> Result<String> {
        if !(1..=10_000).contains(&number) {
            return Err(invalid());
        }
        let mut params = Self::upload(id)?;
        params.insert("partNumber", number.to_string());
        let headers = Fields::from([
            ("host", self.host.clone()),
            ("content-length", size.to_string()),
        ]);
        let signed = self.signer.sign(
            &Method::Put,
            &self.path(key)?,
            params,
            headers,
            "",
            Some(ttl),
        )?;
        Ok(format!("{}{}", self.endpoint, signed.uri))
    }

    pub(crate) fn get_url(&self, key: &str, start: u64, end: u64, ttl: u32) -> Result<String> {
        if end < start {
            return Err(invalid());
        }
        let headers = Fields::from([
            ("host", self.host.clone()),
            ("range", format!("bytes={start}-{end}")),
        ]);
        let signed = self.signer.sign(
            &Method::Get,
            &self.path(key)?,
            Fields::new(),
            headers,
            "",
            Some(ttl),
        )?;
        Ok(format!("{}{}", self.endpoint, signed.uri))
    }

    pub(crate) async fn complete(&self, key: &str, id: &str, parts: &[Part]) -> Result<()> {
        let request = xml::complete_request(parts)?;
        let response = self
            .control(Method::Post, key, Self::upload(id)?, &request)
            .await?;
        xml::completed(&metadata(response).await?)
    }

    async fn remove(&self, key: &str, params: Fields<'_>) -> Result<()> {
        let response = self.control(Method::Delete, key, params, "").await?;
        match response.status_code() {
            200 | 204 | 404 => Ok(()),
            _ => Err(http_error(&response)),
        }
    }
    pub(crate) async fn abort(&self, key: &str, id: &str) -> Result<()> {
        self.remove(key, Self::upload(id)?).await
    }
    pub(crate) async fn delete(&self, key: &str) -> Result<()> {
        self.remove(key, Fields::new()).await
    }
    pub(crate) async fn head(&self, key: &str) -> Result<Option<u64>> {
        let response = self.control(Method::Head, key, Fields::new(), "").await?;
        match response.status_code() {
            404 => Ok(None),
            200 => response
                .headers()
                .get("content-length")?
                .and_then(|v| v.parse().ok())
                .map(Some)
                .ok_or_else(invalid),
            _ => Err(http_error(&response)),
        }
    }
}
