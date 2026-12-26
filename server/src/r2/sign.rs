//! AWS Signature Version 4 for R2's path-style S3 API. Sign the exact
//! encoded path and query sent to R2, including opaque multipart IDs.
use crate::digest;
use chrono::DateTime;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{collections::BTreeMap, fmt::Write};
use worker::{Date, Method, Result};

use super::invalid;

pub(super) type Fields<'a> = BTreeMap<&'a str, String>;

fn encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    out
}

fn query(fields: &Fields<'_>) -> String {
    // Parameter names are fixed ASCII unreserved identifiers.
    fields
        .iter()
        .map(|(k, v)| format!("{k}={}", encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn mac(key: &[u8], text: &str) -> [u8; 32] {
    let mut hmac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    hmac.update(text.as_bytes());
    hmac.finalize().into_bytes().into()
}

pub(super) struct Signer {
    access: String,
    scope: String,
    timestamp: String,
    signing_key: [u8; 32],
}

pub(super) struct Signed {
    pub uri: String,
    pub headers: Fields<'static>,
}

impl Signer {
    pub(super) fn now(access: String, secret: &str) -> Result<Self> {
        let dt =
            DateTime::from_timestamp_millis(Date::now().as_millis() as i64).ok_or_else(invalid)?;
        Ok(Self::at(
            access,
            secret,
            dt.format("%Y%m%dT%H%M%SZ").to_string(),
        ))
    }

    pub(super) fn at(access: String, secret: &str, timestamp: String) -> Self {
        let date = &timestamp[..8];
        let scope = format!("{date}/auto/s3/aws4_request");
        let date_key = mac(format!("AWS4{secret}").as_bytes(), date);
        let region_key = mac(&date_key, "auto");
        let signing_key = mac(&mac(&region_key, "s3"), "aws4_request");
        Self {
            access,
            scope,
            timestamp,
            signing_key,
        }
    }

    // A TTL selects query signing for the daemon. Control calls instead
    // carry Authorization and commit to the SHA-256 of the XML body.
    pub(super) fn sign(
        &self,
        method: &Method,
        path: &str,
        mut params: Fields<'_>,
        mut headers: Fields<'static>,
        body: &str,
        ttl: Option<u32>,
    ) -> Result<Signed> {
        if let Some(ttl) = ttl {
            if !(1..=900).contains(&ttl) {
                return Err(invalid());
            }
            params.insert("X-Amz-Algorithm", "AWS4-HMAC-SHA256".into());
            params.insert(
                "X-Amz-Credential",
                format!("{}/{}", self.access, self.scope),
            );
            params.insert("X-Amz-Date", self.timestamp.clone());
            params.insert("X-Amz-Expires", ttl.to_string());
        } else {
            headers.insert("x-amz-content-sha256", digest(body));
            headers.insert("x-amz-date", self.timestamp.clone());
        }
        let names = headers.keys().copied().collect::<Vec<_>>().join(";");
        let canonical: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let payload = headers
            .get("x-amz-content-sha256")
            .map_or("UNSIGNED-PAYLOAD", String::as_str);
        if ttl.is_some() {
            params.insert("X-Amz-SignedHeaders", names.clone());
        }
        let query = query(&params);
        let request = format!("{method}\n{path}\n{query}\n{canonical}\n{names}\n{payload}");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            self.timestamp,
            self.scope,
            digest(request)
        );
        let signature: String = mac(&self.signing_key, &to_sign)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let uri = if ttl.is_some() {
            format!("{path}?{query}&X-Amz-Signature={signature}")
        } else {
            headers.insert("authorization",format!("AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={names}, Signature={signature}",self.access,self.scope));
            if query.is_empty() {
                path.to_owned()
            } else {
                format!("{path}?{query}")
            }
        };
        Ok(Signed { uri, headers })
    }
}
