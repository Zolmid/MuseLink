//! MuseLink device authentication v1, shared by the native daemon and Wasm Worker.
//! HTTP nonces must also be consumed atomically. The WS counter belongs to one
//! server-generated session, is persisted in its attachment, and starts at 1.
pub mod directory;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::Deserialize;
use serde_json::value::RawValue;
use uuid::Uuid;

const WINDOW_SECS: i64 = 60;

#[derive(Clone)]
pub struct DeviceKey(SigningKey);

pub struct HttpProof {
    pub public_key: String,
    pub nonce: String,
    pub expires_at: i64,
}

// Length-prefix fields, including the protocol purpose. No JSON normalization.
fn record(parts: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for part in parts {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part.as_bytes());
    }
    bytes
}

fn http(origin: &str, path: &str, issued: i64, nonce: &str) -> Vec<u8> {
    record(&[
        "MuseLink.http.v1",
        "GET",
        origin,
        path,
        &issued.to_string(),
        nonce,
    ])
}

fn post(origin: &str, path: &str, issued: i64, nonce: &str, body: &[u8]) -> Vec<u8> {
    let mut data = record(&[
        "MuseLink.http.v2",
        "POST",
        origin,
        path,
        &issued.to_string(),
        nonce,
    ]);
    data.extend_from_slice(&(body.len() as u64).to_be_bytes());
    data.extend_from_slice(body);
    data
}

fn frame(group: &str, session: &str, counter: u64, payload: &str) -> Vec<u8> {
    record(&[
        "MuseLink.ws.v1",
        group,
        session,
        &counter.to_string(),
        payload,
    ])
}

impl DeviceKey {
    pub fn from_hex(seed: &str) -> Option<Self> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(seed, &mut bytes).ok()?;
        Some(Self(SigningKey::from_bytes(&bytes)))
    }

    pub fn public_hex(&self) -> String {
        hex::encode(self.0.verifying_key().to_bytes())
    }

    pub fn http_proof(&self, origin: &str, path: &str, now: i64, nonce: &str) -> String {
        let sig = self.0.sign(&http(origin, path, now, nonce));
        format!(
            "v1.{}.{now}.{nonce}.{}",
            self.public_hex(),
            hex::encode(sig.to_bytes())
        )
    }

    pub fn post_proof(
        &self,
        origin: &str,
        path: &str,
        now: i64,
        nonce: &str,
        body: &[u8],
    ) -> String {
        let sig = self.0.sign(&post(origin, path, now, nonce, body));
        format!(
            "v2.{}.{now}.{nonce}.{}",
            self.public_hex(),
            hex::encode(sig.to_bytes())
        )
    }

    /// Payload is the compact serialized inner JSON object.
    pub fn sign_frame(&self, group: &str, session_id: &str, counter: u64, payload: &str) -> String {
        let sig = self.0.sign(&frame(group, session_id, counter, payload));
        let sig = hex::encode(sig.to_bytes());
        format!(r#"{{"counter":{counter},"signature":"{sig}","payload":{payload}}}"#)
    }
}

fn verify(public_key: &str, signature: &str, data: &[u8]) -> Option<()> {
    let mut key = [0; 32];
    let mut sig = [0; 64];
    hex::decode_to_slice(public_key, &mut key).ok()?;
    hex::decode_to_slice(signature, &mut sig).ok()?;
    VerifyingKey::from_bytes(&key)
        .ok()?
        .verify_strict(data, &Signature::from_bytes(&sig))
        .ok()
}

pub fn verify_http(proof: &str, origin: &str, path: &str, now: i64) -> Option<HttpProof> {
    verify_request(proof, now, "v1", |issued, nonce| {
        http(origin, path, issued, nonce)
    })
}

pub fn verify_post(
    proof: &str,
    origin: &str,
    path: &str,
    now: i64,
    body: &[u8],
) -> Option<HttpProof> {
    verify_request(proof, now, "v2", |issued, nonce| {
        post(origin, path, issued, nonce, body)
    })
}

fn verify_request(
    proof: &str,
    now: i64,
    version: &str,
    data: impl FnOnce(i64, &str) -> Vec<u8>,
) -> Option<HttpProof> {
    if proof.len() > 320 {
        return None;
    }
    let mut parts = proof.split('.');
    if parts.next()? != version {
        return None;
    }
    let public_key = parts.next()?;
    let issued = parts.next()?.parse::<i64>().ok()?;
    let nonce = parts.next()?;
    let signature = parts.next()?;
    if parts.next().is_some()
        || issued.abs_diff(now) > WINDOW_SECS as u64
        || Uuid::parse_str(nonce).ok()?.to_string() != nonce
        || !public_key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    verify(public_key, signature, &data(issued, nonce))?;
    Some(HttpProof {
        public_key: public_key.to_owned(),
        nonce: nonce.to_owned(),
        expires_at: issued.checked_add(WINDOW_SECS)?,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed<'a> {
    counter: u64,
    signature: &'a str,
    #[serde(borrow)]
    payload: &'a RawValue,
}

pub fn verify_frame(
    public_key: &str,
    group: &str,
    session_id: &str,
    expected_counter: u64,
    wire: &str,
) -> Option<String> {
    let signed: Signed<'_> = serde_json::from_str(wire).ok()?;
    if expected_counter == 0 || signed.counter != expected_counter {
        return None;
    }
    let payload = signed.payload.get();
    verify(
        public_key,
        signed.signature,
        &frame(group, session_id, expected_counter, payload),
    )?;
    Some(payload.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    const NONCE: &str = "8c6abf6d-7969-44b0-96fc-b2fbd7efe4d1";
    #[test]
    fn post_covers_method_origin_path_and_exact_bytes() {
        let key = DeviceKey::from_hex(&"23".repeat(32)).unwrap();
        let origin = "https://example.test";
        let path = "/v1/command";
        let body = br#"{"op":"create","operation_id":"1"}"#;
        let p = key.post_proof(origin, path, 50, NONCE, body);
        assert!(verify_post(&p, origin, path, 110, body).is_some());
        assert!(verify_post(&p, origin, path, 111, body).is_none());
        assert!(verify_post(&p, origin, path, 55, b"{}").is_none());
        assert!(verify_post(&p, origin, "/other", 55, body).is_none());
        assert!(verify_post(&p, "https://other.test", path, 55, body).is_none());
        assert!(verify_http(&p, origin, path, 55).is_none());
        assert!(
            verify_post(
                &key.http_proof(origin, path, 50, NONCE),
                origin,
                path,
                55,
                body
            )
            .is_none()
        );
    }
    #[test]
    fn proof_is_bound_to_endpoint_and_time() {
        let key = DeviceKey::from_hex(&"11".repeat(32)).unwrap();
        let proof = key.http_proof("https://example.test", "/groups/a/members", 120, NONCE);
        let check = |host, path, t| verify_http(&proof, host, path, t);
        assert_eq!(
            check("https://example.test", "/groups/a/members", 180)
                .unwrap()
                .expires_at,
            180
        );
        assert!(check("https://example.test", "/groups/a/members", 181).is_none());
        assert!(check("https://example.test", "/groups/a/members", 59).is_none());
        assert!(check("https://example.test", "/groups/a/subscribe", 120).is_none());
        assert!(check("https://other.test", "/groups/a/members", 120).is_none());
    }

    #[test]
    fn frames_require_the_current_session_group_device_counter_and_bytes() {
        let key = DeviceKey::from_hex(&"12".repeat(32)).unwrap();
        let public = key.public_hex();
        let body = r#"{"type":"post","text":"新消息"}"#;
        let wire = key.sign_frame("a", "session", 1, body);
        assert_eq!(
            verify_frame(&public, "a", "session", 1, &wire).as_deref(),
            Some(body)
        );
        assert!(verify_frame(&public, "a", "session", 2, &wire).is_none());
        assert!(verify_frame(&public, "a", "another", 1, &wire).is_none());
        assert!(verify_frame(&public, "b", "session", 1, &wire).is_none());
        assert!(verify_frame(&public, "a", "session", 1, &wire.replace('新', "旧")).is_none());
        assert!(
            verify_frame(
                &DeviceKey::from_hex(&"11".repeat(32)).unwrap().public_hex(),
                "a",
                "session",
                1,
                &wire
            )
            .is_none()
        );
    }
}
