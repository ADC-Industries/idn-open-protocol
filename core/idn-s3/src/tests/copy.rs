//! Copies inside the store, in parts.

use super::*;

/// A large object is copied in parts that join up to the whole, its type and metadata taken
/// along; up to 512 MiB in one request. A part refused: the copy is withdrawn.
#[test]
fn a_large_copy_goes_in_parts() {
    let size = (300u64 << 20) + 7;
    let head = |size: u64| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nETag: \"e\"\r\n\
             Content-Type: audio/ogg\r\nx-amz-meta-sha256: {EMPTY}\r\n\r\n"
        )
        .into_bytes()
    };
    let said = |status: &str, body: &str| {
        let n = body.len();
        format!("HTTP/1.1 {status}\r\nContent-Length: {n}\r\n\r\n{body}").into_bytes()
    };
    let begun = said("200 OK", "<R><UploadId>u1</UploadId></R>");
    let copied = |n: u32| {
        let body = format!("<CopyPartResult><ETag>&quot;p{n}&quot;</ETag></CopyPartResult>");
        said("200 OK", &body)
    };
    let (endpoint, got) = local_server(vec![
        head(512 << 20),
        said("200 OK", "<CopyObjectResult></CopyObjectResult>"),
        head((512 << 20) + size),
        begun.clone(),
        copied(1),
        copied(2),
        copied(3),
        copied(4),
        copied(5),
        copied(6),
        copied(7),
        said("200 OK", "<CompleteMultipartUploadResult/>"),
        head(1 << 30),
        begun,
        copied(1),
        said("403 Forbidden", ""),
        said("204 No Content", ""),
    ]);
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    let wait = Duration::from_secs(10);
    let next = || got.recv_timeout(wait).unwrap();
    let first = |head: &str| head.lines().next().unwrap_or_default().to_owned();

    c.copy("one", "to").unwrap();
    assert_eq!(first(&next().0), "HEAD /clips/one HTTP/1.1");
    let (one, _) = next();
    assert_eq!(first(&one), "PUT /clips/to HTTP/1.1");
    assert!(
        one.contains("\r\nx-amz-copy-source: /clips/one\r\n"),
        "{one}"
    );
    assert!(!one.contains("range"), "{one}");

    c.copy("big", "to").unwrap();
    let _ = next();
    let (start, _) = next();
    assert_eq!(first(&start), "POST /clips/to?uploads= HTTP/1.1");
    assert!(start.contains("\r\ncontent-type: audio/ogg\r\n"), "{start}");
    assert!(
        start.contains(&format!("\r\nx-amz-meta-sha256: {EMPTY}\r\n")),
        "{start}"
    );
    let mut from = 0u64;
    for n in 1..=7 {
        let (part, body) = next();
        assert_eq!(
            first(&part),
            format!("PUT /clips/to?partNumber={n}&uploadId=u1 HTTP/1.1")
        );
        assert!(body.is_empty());
        assert!(
            part.contains("\r\nx-amz-copy-source: /clips/big\r\n"),
            "{part}"
        );
        assert!(
            part.contains("\r\nx-amz-copy-source-if-match: \"e\"\r\n"),
            "{part}"
        );
        let to = (from + (128 << 20)).min((512 << 20) + size);
        let range = format!("\r\nx-amz-copy-source-range: bytes={from}-{}\r\n", to - 1);
        assert!(part.contains(&range), "{range:?} in {part}");
        from = to;
    }
    assert_eq!(from, (512 << 20) + size, "the parts are the whole object");
    let (end, body) = next();
    assert_eq!(first(&end), "POST /clips/to?uploadId=u1 HTTP/1.1");
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("<PartNumber>7</PartNumber><ETag>&quot;p7&quot;</ETag>"),
        "{body}"
    );

    let e = c.copy("big", "to").unwrap_err();
    assert_eq!(refusal(&e).unwrap().status, 403);
    let heads: Vec<String> = (0..5).map(|_| first(&next().0)).collect();
    assert_eq!(heads[4], "DELETE /clips/to?uploadId=u1 HTTP/1.1");
}

/// A large object's copy inside the store is given up between two parts when told, and
/// what was copied is withdrawn.
#[test]
fn a_copy_in_parts_stops_when_told() {
    let size = 1u64 << 40;
    let xml = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    let (endpoint, got) = local_server(vec![
        format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nETag: \"e\"\r\n\r\n").into_bytes(),
        xml(
            "<InitiateMultipartUploadResult><UploadId>u1</UploadId></InitiateMultipartUploadResult>",
        ),
        xml("<CopyPartResult><ETag>&quot;p1&quot;</ETag></CopyPartResult>"),
        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".to_vec(),
    ]);
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    let mut asked = 0;
    let e = c
        .copy_unless("big", "moved/big", &mut || {
            asked += 1;
            asked > 1
        })
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    assert_eq!(asked, 2, "asked before each part");
    let heads: Vec<String> = got.iter().take(4).map(|(h, _)| h).collect();
    assert!(heads[0].starts_with("HEAD "), "{}", heads[0]);
    assert!(heads[1].starts_with("POST ") && heads[1].contains("uploads"));
    assert!(heads[2].starts_with("PUT ") && heads[2].contains("partNumber=1"));
    assert!(
        heads[3].starts_with("DELETE ") && heads[3].contains("uploadId=u1"),
        "{}",
        heads[3]
    );
}
