use super::*;

fn fixture() -> Store {
    Store {
        endpoint: "http://127.0.0.1:18888".into(),
        host: "127.0.0.1:18888".into(),
        bucket: "muselink-files".into(),
        signer: Signer::at(
            "muselink-test".into(),
            "muselink-test-secret",
            "20260102T030405Z".into(),
        ),
    }
}

#[test]
fn sigv4_matches_s3_reference_for_control_and_direct_transfers() -> Result<()> {
    // Fixed output from botocore 1.45.8 S3SigV4Auth and S3SigV4QueryAuth
    // with the loopback fixture credentials and timestamp above.
    let store = fixture();
    let key = "files/f1";
    let id = "abc+/=";
    let put = store.put_url(key, id, 2, 123, 60)?;
    assert!(put.contains("uploadId=abc%2B%2F%3D"));
    assert!(put.ends_with(
        "X-Amz-Signature=f69b8415087d2e188e9e67108f8b1375b4cebdf6532887dadd3d783b25b272d7"
    ));
    let get = store.get_url(key, 3, 19, 60)?;
    assert!(get.ends_with(
        "X-Amz-Signature=3f25edd859c251e60744a36cc65035ab2dd6658ba5ea50fb1c8e6e4bc12e7d23"
    ));
    let create = store.sign_control(
        &Method::Post,
        key,
        Fields::from([("uploads", String::new())]),
        "",
    )?;
    assert_eq!(create.uri, "/muselink-files/files/f1?uploads=");
    assert!(
        create.headers["authorization"].ends_with(
            "Signature=22855ed1f315bfec4fe9ac004106aa5960164b06ce03307935f1a538599ab06d"
        )
    );
    let complete = store.sign_control(
        &Method::Post,
        key,
        Store::upload(id)?,
        "<CompleteMultipartUpload/>",
    )?;
    assert_eq!(complete.headers["if-none-match"], "*");
    assert!(
        complete.headers["authorization"].ends_with(
            "Signature=3166caf360b5ff3b2e529f938e602fa655a953624f2e5c88ae19af9733a07a1b"
        )
    );
    Ok(())
}

#[test]
fn r2_origins_and_numeric_loopback_are_separate() -> Result<()> {
    for host in ["127.0.0.1:8888", "[::1]:8080"] {
        let (_, actual, local) = endpoint(&format!("http://{host}/"), "muselink-files")?;
        assert_eq!(actual, host);
        assert!(local);
    }
    let r2 = "https://00000000000000000000000000000000.r2.cloudflarestorage.com";
    assert!(!endpoint(r2, "muselink-files")?.2);
    assert!(endpoint(r2, "other/bucket").is_err());
    for addr in [
        "http://example.com:8787",
        "https://bucket.r2.dev",
        "http://localhost:8888",
        "http://127.0.0.1:8888/path",
        "http://127.0.0.1:8888?query",
        "http://user@127.0.0.1:8888",
        "http://[::]:8888",
    ] {
        assert!(endpoint(addr, "muselink-files").is_err());
    }
    Ok(())
}

#[test]
fn signed_transfer_bounds_include_empty_objects_and_large_offsets() -> Result<()> {
    let store = fixture();
    assert_ne!(
        store.put_url("f", "id", 1, 0, 900)?,
        store.put_url("f", "id", 1, 1, 900)?
    );
    assert_ne!(
        store.get_url("f", 1 << 33, 1 << 34, 1)?,
        store.get_url("f", 1 << 33, (1 << 34) - 1, 1)?
    );
    for bad in [0, 901] {
        assert!(store.get_url("f", 0, 1, bad).is_err());
        assert!(store.put_url("f", "id", 1, 10, bad).is_err());
    }
    for key in ["", "../files/x", "files/./x", "files//x", "files/x?query"] {
        assert!(store.get_url(key, 0, 1, 60).is_err());
    }
    assert!(store.get_url("f", 8, 1, 60).is_err());
    assert!(store.put_url("f", "id", 0, 10, 60).is_err());
    assert!(store.put_url("f", "id", 10001, 10, 60).is_err());
    Ok(())
}

#[test]
fn r2_xml_pagination_and_completion() -> Result<()> {
    let initiated = r#"<?xml version="1.0" encoding="UTF-8"?>
    <InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
        <Bucket>bucket</Bucket><Key>key</Key><UploadId>id+/=</UploadId>
    </InitiateMultipartUploadResult>"#;
    assert_eq!(xml::created(initiated)?, "id+/=");
    let page = r#"<ListPartsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
        <NextPartNumberMarker>1</NextPartNumberMarker><IsTruncated>true</IsTruncated>
        <Part><PartNumber>1</PartNumber><ETag>&quot;first&quot;</ETag><Size>8388608</Size></Part>
    </ListPartsResult>"#;
    let last = "<ListPartsResult><IsTruncated>false</IsTruncated>
        <Part><PartNumber>2</PartNumber><ETag>second</ETag><Size>11</Size></Part>
    </ListPartsResult>";
    let mut parts = Vec::new();
    assert!(xml::append(&page.replace("Marker>1<", "Marker>0<"), &mut parts).is_err());
    assert_eq!(xml::append(page, &mut parts)?, Some(1));
    assert!(xml::append(page, &mut parts).is_err());
    assert_eq!(xml::append(last, &mut parts)?, None);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].size, 8388608);
    assert_eq!(parts[0].etag, "\"first\"");
    assert!(xml::complete_request(&parts[1..]).is_err());
    assert!(xml::complete_request(&parts)?.contains("<ETag>&quot;first&quot;</ETag>"));
    assert!(xml::completed("<Error><Code>InvalidPart</Code></Error>").is_err());
    xml::completed(
        "<CompleteMultipartUploadResult><ETag>full</ETag></CompleteMultipartUploadResult>",
    )
}
