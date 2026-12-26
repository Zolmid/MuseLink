//! Only S3 control replies contain XML. An HTTP 200 alone cannot confirm
//! success for multipart completion.
use super::{Part, invalid, valid_id};
use serde::Deserialize;
use std::fmt::Write;
use worker::Result;

#[derive(Deserialize)]
enum Reply {
    #[serde(rename = "InitiateMultipartUploadResult")]
    Initiated {
        #[serde(rename = "UploadId")]
        id: String,
    },
    #[serde(rename = "ListPartsResult")]
    Parts {
        #[serde(rename = "IsTruncated")]
        truncated: bool,
        #[serde(rename = "NextPartNumberMarker")]
        next: Option<u32>,
        #[serde(rename = "Part", default)]
        parts: Vec<Part>,
    },
    #[serde(rename = "CompleteMultipartUploadResult")]
    Complete {
        #[serde(rename = "ETag")]
        etag: String,
    },
}

fn reply(text: &str) -> Result<Reply> {
    quick_xml::de::from_str(text.trim()).map_err(|_| invalid())
}

pub(super) fn created(text: &str) -> Result<String> {
    match reply(text)? {
        Reply::Initiated { id } if valid_id(&id) => Ok(id),
        _ => Err(invalid()),
    }
}

pub(super) fn append(text: &str, received: &mut Vec<Part>) -> Result<Option<u32>> {
    let Reply::Parts {
        truncated,
        next,
        parts,
    } = reply(text)?
    else {
        return Err(invalid());
    };
    let mut last = received.last().map_or(0, |p| p.part_number);
    if parts.len() > 1000 || (truncated && parts.is_empty()) {
        return Err(invalid());
    }
    for part in &parts {
        if !part.valid() || part.part_number <= last {
            return Err(invalid());
        }
        last = part.part_number;
    }
    if truncated && (next != Some(last) || last >= 10000) {
        return Err(invalid());
    }
    received.extend(parts);
    Ok(truncated.then_some(last))
}

pub(super) fn complete_request(parts: &[Part]) -> Result<String> {
    if parts.is_empty() || parts.len() > 10000 {
        return Err(invalid());
    }
    let mut request = String::from("<CompleteMultipartUpload>");
    for (i, p) in parts.iter().enumerate() {
        if !p.valid() || p.part_number as usize != i + 1 {
            return Err(invalid());
        }
        write!(
            request,
            "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
            p.part_number,
            quick_xml::escape::escape(&p.etag)
        )
        .unwrap();
    }
    request.push_str("</CompleteMultipartUpload>");
    Ok(request)
}

pub(super) fn completed(text: &str) -> Result<()> {
    match reply(text)? {
        Reply::Complete { etag } if !etag.trim().is_empty() => Ok(()),
        _ => Err(invalid()),
    }
}
