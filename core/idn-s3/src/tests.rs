use super::*;
use std::io::BufRead;

/// The empty payload's hash.
const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn settings() -> Settings {
    Settings {
        endpoint: "https://s3.example.com".into(),
        bucket: "clips".into(),
        access_key: "key".into(),
        secret_key: "hidden-value-1".into(),
        ..Default::default()
    }
}

#[test]
fn settings_are_checked_and_the_secret_is_never_shown() {
    let c = Client::new(settings()).unwrap();
    assert_eq!(c.base, "https://s3.example.com");
    assert_eq!(c.root, "/clips/");
    assert_eq!(c.host, "s3.example.com");
    let shown = format!("{c:?} {:?}", settings());
    assert!(!shown.contains("hidden-value-1"), "{shown}");

    let host_style = Client::new(Settings {
        path_style: false,
        endpoint: "http://store.lan:3900/".into(),
        ..settings()
    })
    .unwrap();
    assert_eq!(host_style.base, "http://clips.store.lan:3900");
    assert_eq!(host_style.root, "/");
    assert_eq!(host_style.host, "clips.store.lan:3900");

    let refused = |change: fn(&mut Settings), word: &str| {
        let mut s = settings();
        change(&mut s);
        let e = Client::new(s).unwrap_err().to_string();
        assert!(e.contains(word), "{e}");
        assert!(!e.contains("hidden-value-1"), "{e}");
    };
    refused(|s| s.endpoint = "s3.example.com".into(), "endpoint");
    refused(
        |s| s.endpoint = "https://s3.example.com/clips".into(),
        "endpoint",
    );
    refused(|s| s.endpoint = "https://".into(), "endpoint");
    refused(|s| s.bucket = "My Bucket".into(), "bucket");
    refused(|s| s.bucket = String::new(), "bucket");
    refused(|s| s.access_key = " ".into(), "access_key");
    refused(|s| s.region = String::new(), "region");
    refused(|s| s.part_mb = 4, "part_mb");
    refused(|s| s.timeout = Duration::ZERO, "timeout");
}

#[test]
fn a_listing_is_read() {
    let xml = "<?xml version=\"1.0\"?><ListBucketResult><Name>clips</Name>\
        <IsTruncated>true</IsTruncated>\
        <Contents><Key>a/1 &amp; 2.opus</Key><Size>120</Size></Contents>\
        <Contents><Key>a/3.opus</Key><Size>7</Size></Contents>\
        <NextContinuationToken>t&lt;1</NextContinuationToken></ListBucketResult>";
    let (first, rest) = block(xml, "Contents").unwrap();
    assert_eq!(tag(first, "Key"), Some("a/1 &amp; 2.opus"));
    assert_eq!(unescape(tag(first, "Key").unwrap()), "a/1 & 2.opus");
    assert_eq!(tag(first, "Size"), Some("120"));
    let (second, rest) = block(rest, "Contents").unwrap();
    assert_eq!(tag(second, "Key"), Some("a/3.opus"));
    assert!(block(rest, "Contents").is_none());
    assert_eq!(
        tag(xml, "NextContinuationToken").map(unescape).unwrap(),
        "t<1"
    );
    assert_eq!(escape("\"a&b\""), "&quot;a&amp;b&quot;");
}

#[test]
fn a_refusal_says_the_status_and_the_stores_code() {
    let a = idn_web::httpc::Answer {
        status: 403,
        headers: Vec::new(),
        body: b"<Error><Code>SignatureDoesNotMatch</Code><Message>x</Message></Error>".to_vec(),
    };
    let e = Client::refused(&a);
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        refusal(&e),
        Some(&Refusal {
            status: 403,
            code: Some("SignatureDoesNotMatch".into()),
            key_refused: false,
        })
    );
    assert_eq!(
        e.to_string(),
        "the object store answered 403 (SignatureDoesNotMatch)"
    );
    assert!(refusal(&io::Error::other("x")).is_none());
}

/// Some stores write a name's characters as numbers (`&#39;` for an apostrophe).
#[test]
fn a_listings_numeric_entities_are_read() {
    let page = parse_list(
        "<ListBucketResult><IsTruncated>true</IsTruncated>\
         <NextContinuationToken>a&#43;b&#x3D;</NextContinuationToken>\
         <Contents><Key>songs/Pastor&#39;s mix.wav</Key>\
         <ETag>&#34;fba9dede&#34;</ETag><Size>3</Size></Contents>\
         <Contents><Key>a&#x27;b &#xE9;&#X65E5; &amp; c</Key><Size>1</Size></Contents>\
         <Contents><Key>named &amp;#39; as text</Key><Size>1</Size></Contents>\
         <Contents><Key>left &#xD800; &#; &#+39; &what; & é&</Key><Size>1</Size></Contents>\
         <CommonPrefixes><Prefix>Pastor&#39;s/</Prefix></CommonPrefixes>\
         </ListBucketResult>",
    );
    let keys: Vec<&str> = page.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "songs/Pastor's mix.wav",
            "a'b é日 & c",
            "named &#39; as text",
            "left &#xD800; &#; &#+39; &what; & é&",
        ]
    );
    assert_eq!(page.objects[0].etag, "fba9dede");
    assert_eq!(page.folders, ["Pastor's/"]);
    assert_eq!(page.next.as_deref(), Some("a+b="));
}

#[test]
fn a_listing_gives_times_tags_and_folders() {
    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <ListBucketResult><Name>clips</Name><Prefix>a/</Prefix><Delimiter>/</Delimiter>\
        <IsTruncated>false</IsTruncated>\
        <Contents><Key>a/1.opus</Key><LastModified>2009-10-12T17:50:30.000Z</LastModified>\
        <ETag>&quot;fba9dede5f27731c9771645a39863328&quot;</ETag><Size>434234</Size>\
        <StorageClass>STANDARD</StorageClass></Contents>\
        <Contents><Key>a/2.opus</Key><Size>7</Size></Contents>\
        <CommonPrefixes><Prefix>a/b c/</Prefix></CommonPrefixes>\
        <CommonPrefixes><Prefix>a/x &amp; y/</Prefix></CommonPrefixes>\
        <CommonPrefixes><Prefix>a/é日/</Prefix></CommonPrefixes>\
        </ListBucketResult>";
    let page = parse_list(xml);
    assert_eq!(
        page.objects,
        vec![
            Object {
                key: "a/1.opus".into(),
                size: 434_234,
                modified: Some(1_255_369_830),
                etag: "fba9dede5f27731c9771645a39863328".into(),
            },
            Object {
                key: "a/2.opus".into(),
                size: 7,
                modified: None,
                etag: String::new(),
            },
        ]
    );
    assert_eq!(page.folders, vec!["a/b c/", "a/x & y/", "a/é日/"]);
    assert_eq!(page.next, None);
    let names: Vec<String> = page
        .folders
        .iter()
        .filter_map(|f| folder_name("a/", f))
        .collect();
    assert_eq!(names, vec!["b c", "x & y", "é日"]);

    let more = parse_list(
        "<ListBucketResult><IsTruncated>true</IsTruncated>\
         <NextContinuationToken>1/a+b==</NextContinuationToken></ListBucketResult>",
    );
    assert_eq!(more.next.as_deref(), Some("1/a+b=="));
    assert!(more.objects.is_empty() && more.folders.is_empty());

    assert_eq!(folder_prefix(""), "");
    assert_eq!(folder_prefix("a/b"), "a/b/");
    assert_eq!(folder_prefix("a/b/"), "a/b/");
    assert_eq!(folder_name("", "top/").as_deref(), Some("top"));
    assert_eq!(folder_name("a/", "b/"), None);
    assert_eq!(folder_name("a/", "a//"), None);
}

#[test]
fn times_are_read_as_the_store_writes_them() {
    assert_eq!(rfc3339("2009-10-12T17:50:30.000Z"), Some(1_255_369_830));
    assert_eq!(rfc3339("2009-10-12T17:50:30Z"), Some(1_255_369_830));
    assert_eq!(rfc3339("2009-10-12T19:50:30+02:00"), Some(1_255_369_830));
    assert_eq!(rfc3339("2009-10-12T12:50:30-0500"), Some(1_255_369_830));
    assert_eq!(rfc3339("2000-02-29T23:59:59Z"), Some(951_868_799));
    assert_eq!(rfc3339("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(rfc3339("1969-12-31T23:59:59Z"), None);
    assert_eq!(rfc3339("2009-13-12T17:50:30Z"), None);
    assert_eq!(rfc3339("2009-10-12T17:50:30"), None);
    assert_eq!(rfc3339("yesterday"), None);
    assert_eq!(rfc3339(""), None);
    assert_eq!(
        http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(784_111_777)
    );
    assert_eq!(
        http_date("Mon, 21 Dec 2026 10:00:00 GMT"),
        Some(1_797_847_200)
    );
    assert_eq!(http_date("Sun, 06 Nov 1994 08:49:37"), None);
    assert_eq!(http_date("Sun, 06 Foo 1994 08:49:37 GMT"), None);
    assert_eq!(http_date("Sunday, 06-Nov-94 08:49:37 GMT"), None);
    // (The same calendar as the signing's dates, turned the other way.)
    let (date, _) = sign::stamps(1_797_811_200);
    assert_eq!(date, "20261221");
    assert_eq!(rfc3339("2026-12-21T00:00:00Z"), Some(1_797_811_200));
}

#[test]
fn a_heads_answer_gives_size_time_and_tag() {
    let answer = |headers: &[(&str, &str)]| idn_web::httpc::Answer {
        status: 200,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        body: Vec::new(),
    };
    assert_eq!(
        head_of(&answer(&[
            ("content-length", "10"),
            ("last-modified", "Sun, 06 Nov 1994 08:49:37 GMT"),
            ("etag", "\"abc-2\""),
        ]))
        .unwrap(),
        Head {
            size: 10,
            modified: Some(784_111_777),
            etag: "abc-2".into(),
            sha256: None,
        }
    );
    assert_eq!(
        head_of(&answer(&[("content-length", "0")])).unwrap(),
        Head {
            size: 0,
            modified: None,
            etag: String::new(),
            sha256: None,
        }
    );
    // A SHA-256 noted with it, in small letters; what isn't one is none.
    let noted = |s: &str| {
        head_of(&answer(&[("content-length", "0"), (SUM_HEADER, s)]))
            .unwrap()
            .sha256
    };
    assert_eq!(noted(&EMPTY.to_ascii_uppercase()).as_deref(), Some(EMPTY));
    assert_eq!(noted("abc"), None);
    assert!(head_of(&answer(&[("etag", "\"x\"")])).is_err());
    assert_eq!(bare_etag("W/\"x\""), "x");
    assert_eq!(bare_etag(" \"x\" "), "x");
}

#[test]
fn keys_are_encoded_in_the_path_the_signature_and_a_copys_source() {
    let c = Client::new(settings()).unwrap();
    let key = "a b/c+d é日本#?%&=;~_.-x";
    let enc = "a%20b/c%2Bd%20%C3%A9%E6%97%A5%E6%9C%AC%23%3F%25%26%3D%3B~_.-x";
    let (target, headers) = c
        .signed("GET", key, &[("prefix", "x y+é/")], &[], EMPTY)
        .unwrap();
    assert_eq!(target, format!("/clips/{enc}?prefix=x%20y%2B%C3%A9%2F"));
    assert!(headers.iter().any(|(k, v)| k == "Authorization"
        && v.starts_with("AWS4-HMAC-SHA256 Credential=key/")));
    assert!(!format!("{headers:?}").contains("hidden-value-1"));
    let host_style = Client::new(Settings {
        path_style: false,
        ..settings()
    })
    .unwrap();
    assert_eq!(
        host_style.signed("PUT", key, &[], &[], EMPTY).unwrap().0,
        format!("/{enc}")
    );
    // The copy's source names the bucket and the key, encoded as in a path.
    let source = copy_source("clips", key);
    assert_eq!(source, format!("/clips/{enc}"));
    // What is signed is the path as sent, not encoded a second time.
    let (put, _) = c
        .signed(
            "PUT",
            key,
            &[],
            &[("x-amz-copy-source", source.as_str())],
            EMPTY,
        )
        .unwrap();
    let (request, signed) = sign::canonical(
        "PUT",
        &put,
        "",
        &[
            ("host", "s3.example.com"),
            ("x-amz-copy-source", source.as_str()),
        ],
        EMPTY,
    );
    assert!(
        request.starts_with(&format!("PUT\n/clips/{enc}\n\nhost:s3.example.com\n")),
        "{request}"
    );
    assert!(
        request.contains(&format!("\nx-amz-copy-source:/clips/{enc}\n")),
        "{request}"
    );
    assert_eq!(signed, "host;x-amz-copy-source");
    assert!(c.signed("GET", "a\nb", &[], &[], EMPTY).is_err());
}

#[test]
fn a_large_object_stays_under_ten_thousand_parts() {
    assert_eq!(part_size(8, 6 << 30), 8 << 20);
    let big = 100u64 << 30;
    assert_eq!(part_size(8, big), 11 << 20);
    assert!(big.div_ceil(part_size(8, big)) <= 10_000);
    let most = 5u64 << 40;
    let p = part_size(64, most);
    assert!(most.div_ceil(p) <= 10_000 && p.is_multiple_of(1 << 20) && p <= 5 << 30);
}

/// A server on this machine that answers its connections in turn, one each from
/// `answers`, and hands back each request's head and body.
fn local_server(answers: Vec<Vec<u8>>) -> (String, std::sync::mpsc::Receiver<(String, Vec<u8>)>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for answer in answers {
            let Ok((s, _)) = l.accept() else {
                return;
            };
            let mut r = io::BufReader::new(s);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                match r.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line == "\r\n" => break,
                    Ok(_) => head.push_str(&line),
                }
            }
            let len = head
                .lines()
                .find_map(|l| {
                    let l = l.to_ascii_lowercase();
                    l.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            if r.read_exact(&mut body).is_err() {
                continue;
            }
            let mut s = r.into_inner();
            let _ = s.write_all(&answer);
            // (Ended before its request is told of: the next one finds it ended.)
            drop(s);
            let _ = tx.send((head, body));
        }
    });
    (format!("http://{addr}"), rx)
}

#[test]
fn a_body_goes_in_slices_and_an_answer_is_handed_on_as_it_comes() {
    let ok = b"HTTP/1.1 200 OK\r\nETag: \"t\"\r\nContent-Length: 0\r\n\r\n".to_vec();
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                    4\r\nabcd\r\n3\r\nefg\r\n0\r\n\r\n"
        .to_vec();
    let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
    let refused = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 40\r\n\r\n\
                    <Error><Code>AccessDenied</Code></Error>"
        .to_vec();
    let (endpoint, got) = local_server(vec![ok, chunked.clone(), chunked, missing, refused]);
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    // A body is sent a slice at a time, each told as it goes.
    let body = vec![7u8; 300 << 10];
    let mut slices = Vec::new();
    let a = c
        .open("PUT", "a b/c", &[], &[], Some(&body), &mut |n| {
            slices.push(n);
            Ok(())
        })
        .unwrap();
    assert_eq!(a.status, 200);
    assert_eq!(a.header("etag"), Some("\"t\""));
    assert!(slices.iter().all(|&n| n > 0 && n <= STEP));
    assert_eq!(slices.iter().sum::<usize>(), body.len());
    let (head, sent) = got.recv().unwrap();
    assert!(
        head.starts_with("PUT /clips/a%20b/c HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.contains("\r\nAuthorization: AWS4-HMAC-SHA256 "),
        "{head}"
    );
    assert!(!head.contains("hidden-value-1"));
    assert!(sent == body);
    // A read is handed on as it comes; an error from the sink stops it.
    let mut pieces = Vec::new();
    let n = c
        .get_stream("k", &mut |p| {
            pieces.extend_from_slice(p);
            Ok(())
        })
        .unwrap();
    assert_eq!((n, pieces.as_slice()), (Some(7), &b"abcdefg"[..]));
    let mut calls = 0;
    let e = c
        .get_stream("k", &mut |_| {
            calls += 1;
            Err(io::Error::new(io::ErrorKind::Interrupted, "enough"))
        })
        .unwrap_err();
    assert_eq!((e.kind(), calls), (io::ErrorKind::Interrupted, 1));
    assert_eq!(c.get_stream("gone", &mut |_| Ok(())).unwrap(), None);
    let e = c.get_stream("k", &mut |_| Ok(())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
}

/// Each kind of request, byte for byte as a store gets it: the request line, the headers in
/// their order, the body. (The `Authorization` is worked out from what else was sent; how it
/// is worked out has its own test, against the published example.)
#[test]
fn requests_go_out_as_they_are_signed() {
    let said = |status: &str, body: &str| {
        format!(
            "HTTP/1.1 {status}\r\nETag: \"t\"\r\nContent-Range: bytes 2-4/9\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    let begun = "<R><UploadId>u/1</UploadId></R>";
    let (endpoint, got) = local_server(vec![
        said("200 OK", ""),
        said("206 Partial Content", "abc"),
        said("200 OK", ""),
        said("204 No Content", ""),
        said("200 OK", "<ListBucketResult></ListBucketResult>"),
        said("200 OK", ""),
        said("200 OK", ""),
        said("200 OK", begun),
        said("200 OK", ""),
        said("200 OK", ""),
        said("200 OK", ""),
    ]);
    let c = Client::new(Settings {
        endpoint,
        part_mb: 5,
        ..settings()
    })
    .unwrap();
    let wait = Duration::from_secs(10);
    // The next request: `extra` its headers beside those of every one.
    let next =
        |method: &str, path: &str, query: &str, extra: &[(&str, &str)], body: Option<&[u8]>| {
            let (head, sent) = got.recv_timeout(wait).unwrap();
            assert!(sent == body.unwrap_or_default());
            let date = head
                .lines()
                .find_map(|l| l.strip_prefix("x-amz-date: "))
                .expect("a date");
            let d = |r: std::ops::Range<usize>| &date[r];
            let unix = rfc3339(&format!(
                "{}-{}-{}T{}:{}:{}Z",
                d(0..4),
                d(4..6),
                d(6..8),
                d(9..11),
                d(11..13),
                d(13..15)
            ))
            .unwrap();
            let sum = sign::sha256_hex(body.unwrap_or_default());
            let mut signed = vec![
                ("host", c.host.as_str()),
                ("x-amz-content-sha256", sum.as_str()),
                ("x-amz-date", date),
            ];
            signed.extend_from_slice(extra);
            let authorization = sign::Signer {
                access_key: "key",
                secret_key: "hidden-value-1",
                region: "us-east-1",
            }
            .authorization(method, path, query, &signed, &sum, unix);
            let target = if query.is_empty() {
                path.to_owned()
            } else {
                format!("{path}?{query}")
            };
            let mut want = format!(
                "{method} {target} HTTP/1.1\r\nHost: {}\r\nUser-Agent: idn-open-protocol\r\n\
             x-amz-content-sha256: {sum}\r\nx-amz-date: {date}\r\n",
                c.host
            );
            for (k, v) in extra {
                want.push_str(&format!("{k}: {v}\r\n"));
            }
            want.push_str(&format!("Authorization: {authorization}\r\n"));
            if let Some(b) = body {
                want.push_str(&format!("Content-Length: {}\r\n", b.len()));
            }
            assert_eq!(head, want);
        };

    c.put("a b/é", b"hello", "audio/ogg").unwrap();
    let typed = [("content-type", "audio/ogg")];
    next("PUT", "/clips/a%20b/%C3%A9", "", &typed, Some(b"hello"));
    let part = c.get_range("k", 2, 3).unwrap();
    assert_eq!(part, Some((b"abc".to_vec(), 9)));
    next("GET", "/clips/k", "", &[("range", "bytes=2-4")], None);
    assert_eq!(c.head("k").unwrap(), Some(0));
    next("HEAD", "/clips/k", "", &[], None);
    c.delete("k").unwrap();
    next("DELETE", "/clips/k", "", &[], None);
    c.list_page("a/", Some("t+1"), 10).unwrap();
    let query = "continuation-token=t%2B1&list-type=2&max-keys=10&prefix=a%2F";
    next("GET", "/clips/", query, &[], None);
    c.copy("a b", "c").unwrap();
    next("HEAD", "/clips/a%20b", "", &[], None);
    let source = [("x-amz-copy-source", "/clips/a%20b")];
    next("PUT", "/clips/c", "", &source, Some(b""));

    let tmp = idn_common::testing::TempDir::new("s3-requests");
    let file = tmp.join("large");
    let data = vec![3u8; (5 << 20) + 9];
    std::fs::write(&file, &data).unwrap();
    c.put_file("p", &file, "audio/ogg", &mut |_, _| true)
        .unwrap();
    next("POST", "/clips/p", "uploads=", &typed, Some(b""));
    let query = "partNumber=1&uploadId=u%2F1";
    next("PUT", "/clips/p", query, &[], Some(&data[..5 << 20]));
    let query = "partNumber=2&uploadId=u%2F1";
    next("PUT", "/clips/p", query, &[], Some(&data[5 << 20..]));
    let parts = "<CompleteMultipartUpload>\
                 <Part><PartNumber>1</PartNumber><ETag>&quot;t&quot;</ETag></Part>\
                 <Part><PartNumber>2</PartNumber><ETag>&quot;t&quot;</ETag></Part>\
                 </CompleteMultipartUpload>";
    let query = "uploadId=u%2F1";
    next("POST", "/clips/p", query, &[], Some(parts.as_bytes()));
}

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

/// A part that finds the store busy, or its answer lost, is sent again under its number; the
/// bytes sent for nothing aren't counted, and a stop during the wait ends the upload.
#[test]
fn a_part_that_fails_is_sent_again() {
    let said = |status: &str, more: &str, body: &str| {
        let n = body.len();
        format!("HTTP/1.1 {status}\r\n{more}Content-Length: {n}\r\n\r\n{body}").into_bytes()
    };
    let begun = said("200 OK", "", "<R><UploadId>u1</UploadId></R>");
    let part = said("200 OK", "ETag: \"t\"\r\n", "");
    let busy = said("503 Slow Down", "", "");
    let (endpoint, got) = local_server(vec![
        begun.clone(),
        part.clone(),
        busy.clone(),
        part.clone(),
        said("200 OK", "", "<CompleteMultipartUploadResult/>"),
        begun,
        part,
        busy,
        said("204 No Content", "", ""),
    ]);
    let c = Client::new(Settings {
        endpoint,
        part_mb: 5,
        ..settings()
    })
    .unwrap();
    let tmp = idn_common::testing::TempDir::new("s3-part-again");
    let file = tmp.join("large");
    let (whole, first) = ((5u64 << 20) + 9, 5u64 << 20);
    std::fs::write(&file, vec![1u8; whole as usize]).unwrap();
    let wait = Duration::from_secs(10);
    let line = || {
        let (head, _) = got.recv_timeout(wait).unwrap();
        head.lines().next().unwrap_or_default().to_owned()
    };
    let mut told = Vec::new();
    c.put_file("large", &file, "", &mut |done, _| {
        told.push(done);
        true
    })
    .unwrap();
    assert_eq!(told.last(), Some(&whole));
    let back = told.windows(2).position(|w| w[1] < w[0]).unwrap();
    assert_eq!((told[back], told[back + 1]), (whole, first));
    let lines: Vec<String> = (0..5).map(|_| line()).collect();
    assert!(lines[1].contains("partNumber=1"), "{lines:?}");
    assert!(
        lines[2].contains("partNumber=2") && lines[3].contains("partNumber=2"),
        "{lines:?}"
    );
    assert!(
        lines[4].starts_with("POST ") && lines[4].contains("uploadId=u1"),
        "{lines:?}"
    );

    let mut most = 0;
    let e = c
        .put_file("large", &file, "", &mut |done, _| {
            most = most.max(done);
            done == most
        })
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    let lines: Vec<String> = (0..4).map(|_| line()).collect();
    assert!(lines[3].starts_with("DELETE "), "{lines:?}");
}

/// The requests of one client go over one connection while the store leaves it open.
#[test]
fn a_clients_requests_share_a_connection() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", l.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut r = io::BufReader::new(l.accept().unwrap().0);
        let mut firsts = Vec::new();
        loop {
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                if r.read_line(&mut head).unwrap() == 0 {
                    return firsts;
                }
            }
            assert!(!head.contains("Connection:"), "{head}");
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "))
                .map_or(0, |n| n.parse().unwrap());
            let mut body = vec![0u8; length];
            r.read_exact(&mut body).unwrap();
            firsts.push(head.lines().next().unwrap().to_owned());
            let _ = r
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nETag: \"t\"\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    c.put("a", b"0123", "").unwrap();
    // (Its clones share them.)
    c.clone().delete("a").unwrap();
    assert_eq!(c.head("b").unwrap(), Some(0));
    assert_eq!(c.get_stream("b", &mut |_| Ok(())).unwrap(), Some(0));
    drop(c);
    let firsts = server.join().unwrap();
    assert_eq!(firsts.len(), 4, "{firsts:?}");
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

#[test]
fn a_transfer_tells_its_progress_often_and_stops_when_told() {
    let size = 200usize << 10;
    let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let ok = b"HTTP/1.1 200 OK\r\nETag: \"t\"\r\nContent-Length: 0\r\n\r\n".to_vec();
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nETag: \"e\"\r\n\r\n");
    let mut range = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{size}\r\n\
         Content-Length: {size}\r\n\r\n",
        size - 1
    )
    .into_bytes();
    range.extend_from_slice(&data);
    let (endpoint, got) = local_server(vec![
        ok.clone(),
        ok,
        head.clone().into_bytes(),
        range,
        head.into_bytes(),
    ]);
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    let tmp = std::env::temp_dir().join(format!("idn-s3-unit-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let from = tmp.join("up.bin");
    std::fs::write(&from, &data).unwrap();
    let all = size as u64;

    // Up: told after every slice sent.
    let mut told = vec![(0, all)];
    c.put_file("up", &from, "", &mut |done, of| {
        told.push((done, of));
        true
    })
    .unwrap();
    assert!(
        told.windows(2)
            .all(|w| w[1].0 > w[0].0 && w[1].0 - w[0].0 <= STEP as u64)
    );
    assert_eq!(told.last(), Some(&(all, all)));
    assert!(got.recv().unwrap().1 == data);
    // Stopped: an error of its own kind, nothing more sent.
    let e = c.put_file("up", &from, "", &mut |_, _| false).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);

    // Down: told as the bytes come, from a range that asks for the object first seen.
    let to = tmp.join("down.bin");
    let mut told = vec![(0, all)];
    assert!(
        c.get_to_file("down", &to, &mut |done, of| {
            told.push((done, of));
            true
        })
        .unwrap()
    );
    assert!(
        told.windows(2)
            .all(|w| w[1].0 > w[0].0 && w[1].0 - w[0].0 < 2 * STEP as u64)
    );
    assert_eq!(told.last(), Some(&(all, all)));
    assert!(std::fs::read(&to).unwrap() == data);
    let (_, _) = got.recv().unwrap();
    let (get, _) = got.recv().unwrap();
    assert!(get.contains("\r\nrange: bytes=0-\r\n"), "{get}");
    assert!(get.contains("\r\nif-match: \"e\"\r\n"), "{get}");
    // Already whole here: nothing more is fetched.
    let _ = std::fs::remove_file(&to);
    std::fs::write(tmp.join("down.bin.part"), &data).unwrap();
    assert!(c.get_to_file("down", &to, &mut |_, _| true).unwrap());
    assert!(std::fs::read(&to).unwrap() == data);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A file's SHA-256 goes with it as metadata, for one sent in one request and one sent in
/// parts; working it out can be stopped, before anything is sent.
#[test]
fn a_files_sum_is_noted_with_the_object() {
    let ok = b"HTTP/1.1 200 OK\r\nETag: \"t\"\r\nContent-Length: 0\r\n\r\n".to_vec();
    let xml = "<R><UploadId>u1</UploadId></R>";
    let begun = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{xml}",
        xml.len()
    )
    .into_bytes();
    let (endpoint, got) = local_server(vec![
        ok.clone(),
        ok.clone(),
        begun,
        ok.clone(),
        ok.clone(),
        ok,
    ]);
    let c = Client::new(Settings {
        endpoint,
        part_mb: 5,
        ..settings()
    })
    .unwrap();
    let tmp = idn_common::testing::TempDir::new("s3-sum");
    let (small, large) = (tmp.join("small"), tmp.join("large"));
    std::fs::write(&small, b"abc").unwrap();
    let data: Vec<u8> = (0..(5usize << 20) + 9).map(|i| (i % 251) as u8).collect();
    std::fs::write(&large, &data).unwrap();
    let wait = Duration::from_secs(10);
    let noted = |head: &str| {
        let line = head
            .lines()
            .find_map(|l| l.strip_prefix("x-amz-meta-sha256: "));
        line.map(str::to_owned)
    };
    c.put_file_with_sum("small", &small, "", &mut |_, _| true)
        .unwrap();
    let head = got.recv_timeout(wait).unwrap().0;
    assert_eq!(noted(&head), Some(sign::sha256_hex(b"abc")), "{head}");
    assert!(head.contains(";x-amz-meta-sha256,"), "signed too: {head}");
    // Not asked for: not noted.
    c.put_file("small", &small, "", &mut |_, _| true).unwrap();
    assert_eq!(noted(&got.recv_timeout(wait).unwrap().0), None);
    let mut told = Vec::new();
    c.put_file_with_sum("large", &large, "", &mut |done, _| {
        told.push(done);
        true
    })
    .unwrap();
    assert_eq!((told[0], told.last()), (0, Some(&(data.len() as u64))));
    let (head, _) = got.recv_timeout(wait).unwrap();
    assert!(head.starts_with("POST ") && head.contains("uploads"));
    assert_eq!(noted(&head), Some(sign::sha256_hex(&data)), "{head}");
    // (The parts carry the whole file, from its beginning.)
    let first = got.recv_timeout(wait).unwrap().1;
    let second = got.recv_timeout(wait).unwrap().1;
    assert!([first, second].concat() == data);
    let _ = got.recv_timeout(wait).unwrap();
    // Stopped while it is worked out: nothing is asked of the store.
    let e = c
        .put_file_with_sum("large", &large, "", &mut |_, _| false)
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(got.try_recv().is_err());
}

/// A file written to between the look for its SHA-256 and its last part: the upload is
/// withdrawn, never ended with a sum of other content.
#[test]
fn a_file_changed_while_it_is_sent_is_no_object() {
    let ok = b"HTTP/1.1 200 OK\r\nETag: \"t\"\r\nContent-Length: 0\r\n\r\n".to_vec();
    let xml = "<R><UploadId>u1</UploadId></R>";
    let begun = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{xml}",
        xml.len()
    )
    .into_bytes();
    let (endpoint, got) = local_server(vec![begun, ok.clone(), ok.clone(), ok]);
    let c = Client::new(Settings {
        endpoint,
        part_mb: 5,
        ..settings()
    })
    .unwrap();
    let tmp = idn_common::testing::TempDir::new("s3-changed");
    let file = tmp.join("large");
    std::fs::write(&file, vec![1u8; (5 << 20) + 9]).unwrap();
    // (The same size, another time.)
    let e = c
        .put_file_with_sum("large", &file, "", &mut |done, _| {
            if done > 0 {
                let f = File::options().write(true).open(&file).unwrap();
                f.set_modified(UNIX_EPOCH + Duration::from_secs(1_000))
                    .unwrap();
            }
            true
        })
        .unwrap_err();
    assert!(e.to_string().contains("changed while it was sent"), "{e}");
    let wait = Duration::from_secs(10);
    let heads: Vec<String> = (0..4).map(|_| got.recv_timeout(wait).unwrap().0).collect();
    assert!(heads[0].starts_with("POST ") && heads[2].contains("partNumber=2"));
    assert!(
        heads[3].starts_with("DELETE ") && heads[3].contains("uploadId=u1"),
        "{}",
        heads[3]
    );
}

/// Uploads begun and not ended are listed page after page, with when each last got a part,
/// and withdrawn by key and id.
#[test]
fn uploads_not_ended_are_listed_and_withdrawn() {
    let xml = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    let gone = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
    let (endpoint, got) = local_server(vec![
        xml("<ListMultipartUploadsResult><Prefix>a/</Prefix>\
             <NextKeyMarker>a/x &amp; y</NextKeyMarker>\
             <NextUploadIdMarker>u1</NextUploadIdMarker><IsTruncated>true</IsTruncated>\
             <Upload><Key>a/x &amp; y</Key><UploadId>u1</UploadId>\
             <Initiated>2026-12-21T10:00:00.000Z</Initiated></Upload>\
             </ListMultipartUploadsResult>"),
        xml(
            "<ListMultipartUploadsResult><IsTruncated>false</IsTruncated>\
             <Upload><Key>a/z</Key><UploadId>u2</UploadId></Upload>\
             </ListMultipartUploadsResult>",
        ),
        xml("<ListPartsResult><IsTruncated>true</IsTruncated>\
             <NextPartNumberMarker>1</NextPartNumberMarker><Part><PartNumber>1</PartNumber>\
             <LastModified>2026-12-21T10:00:00Z</LastModified></Part></ListPartsResult>"),
        xml("<ListPartsResult><IsTruncated>false</IsTruncated><Part>\
             <PartNumber>2</PartNumber><LastModified>2026-12-21T10:00:09Z</LastModified>\
             </Part></ListPartsResult>"),
        gone.clone(),
        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".to_vec(),
        gone,
    ]);
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    let mut all = Vec::new();
    c.list_uploads("a/", &mut |u| {
        all.push(u);
        Ok(())
    })
    .unwrap();
    let upload = |key: &str, id: &str, started| Upload {
        key: key.into(),
        id: id.into(),
        started,
    };
    assert_eq!(
        all,
        [
            upload("a/x & y", "u1", Some(1_797_847_200)),
            upload("a/z", "u2", None)
        ]
    );
    assert_eq!(c.last_part("a/z", "u2").unwrap(), Some(1_797_847_209));
    assert_eq!(c.last_part("a/z", "u3").unwrap(), None);
    c.abort_upload("a/z", "u2").unwrap();
    c.abort_upload("a/z", "u2").unwrap();
    let heads: Vec<String> = got.iter().take(7).map(|(h, _)| h).collect();
    let first = heads[0].lines().next().unwrap();
    assert!(
        first.contains("uploads=") && first.contains("prefix=a%2F") && !first.contains("marker"),
        "{first}"
    );
    assert!(
        heads[1].contains("key-marker=a%2Fx%20%26%20y") && heads[1].contains("upload-id-marker=u1"),
        "{}",
        heads[1]
    );
    assert!(heads[3].contains("part-number-marker=1"), "{}", heads[3]);
    assert!(
        heads[5].starts_with("DELETE /clips/a/z?uploadId=u2 "),
        "{}",
        heads[5]
    );
}

/// Another server's page, and a list that says there is more and not where it begins, are
/// errors, never a short list.
#[test]
fn an_answer_that_is_no_whole_list_is_an_error() {
    let page = "<!DOCTYPE html><html><body>Sign in</body></html>";
    let client = |body: &str| {
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let (endpoint, _) = local_server(vec![answer]);
        Client::new(Settings {
            endpoint,
            ..settings()
        })
        .unwrap()
    };
    // The list of a store that knows only the first form of it, which names no token.
    let old = "<ListBucketResult xmlns=\"http://s3.example.com/\"><IsTruncated>true</IsTruncated>\
               <NextMarker>a/1</NextMarker><Contents><Key>a/1</Key><Size>1</Size></Contents>\
               </ListBucketResult>";
    let empty_token = "<ListBucketResult><IsTruncated>true</IsTruncated>\
                       <NextContinuationToken></NextContinuationToken></ListBucketResult>";
    for body in [page, old, empty_token] {
        let said = [
            client(body).check().unwrap_err(),
            client(body).list_all("a/", &mut |_| Ok(())).unwrap_err(),
            client(body).list_folders("a").unwrap_err(),
        ];
        for e in said {
            assert!(refusal(&e).is_none(), "{e}");
            let e = e.to_string();
            assert!(e.contains("doesn't support listing"), "{e}");
            assert!(!e.contains("hidden-value-1"), "{e}");
        }
    }
    // A whole one, its root with a namespace as stores write it.
    client(&old.replace("true", "false")).check().unwrap();

    let uploads = "<ListMultipartUploadsResult><IsTruncated>true</IsTruncated>\
                   </ListMultipartUploadsResult>";
    for body in [page, uploads] {
        assert!(client(body).list_uploads("a/", &mut |_| Ok(())).is_err());
    }
    let parts = "<ListPartsResult><IsTruncated>true</IsTruncated><Part>\
                 <LastModified>2026-12-21T10:00:00Z</LastModified></Part></ListPartsResult>";
    for body in [page, parts] {
        assert!(client(body).last_part("a/z", "u1").is_err());
    }
}

/// A store whose listing never ends (the same page again, empty pages for ever, more than one
/// listing may be) is given up with an error; one stopped in between ends there.
#[test]
fn a_listing_that_never_ends_is_given_up() {
    // (`next`: the token the page `n` names, `keys` its objects.)
    let store = |next: fn(usize) -> String, keys: usize, most: ListMost| {
        let answers = (0..40).map(|n| {
            let objects: String = (0..keys)
                .map(|k| format!("<Contents><Key>a/{n}-{k}</Key><Size>1</Size></Contents>"))
                .collect();
            let body = format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>{}</NextContinuationToken>{objects}</ListBucketResult>",
                next(n)
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        });
        let (endpoint, _) = local_server(answers.collect());
        Client::new(Settings {
            endpoint,
            listing: most,
            ..settings()
        })
        .unwrap()
    };
    let most = ListMost {
        empty_pages: 3,
        ..Default::default()
    };
    let same: fn(usize) -> String = |_| "t".into();
    let other: fn(usize) -> String = |n| format!("t{n}");
    let given_up = |c: &Client| {
        let e = [
            c.list_all("a/", &mut |_| Ok(())).unwrap_err(),
            c.list_folders("a").unwrap_err(),
            c.list("a/", 10_000).unwrap_err(),
        ];
        for e in e {
            assert!(e.to_string().contains("given up"), "{e}");
        }
    };
    given_up(&store(same, 1, most));
    given_up(&store(other, 0, most));
    let few = |entries, pages, name_bytes| ListMost {
        entries,
        pages,
        name_bytes,
        ..most
    };
    given_up(&store(other, 2, few(5, 100, 1 << 20)));
    given_up(&store(other, 2, few(1000, 3, 1 << 20)));
    let mut seen = 0;
    let c = store(other, 2, few(1000, 100, 20));
    let e = c.list_all("a/", &mut |_| {
        seen += 1;
        Ok(())
    });
    assert!(e.unwrap_err().to_string().contains("given up") && seen < 10);
    // Stopped: before the next page, though none of them has anything in it.
    let stop = Arc::new(AtomicBool::new(true));
    let c = store(other, 0, most).stopped_by(stop);
    let e = c.list_all("a/", &mut |_| Ok(())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
}

/// A file that would need more than 10,000 parts of the size set is sent in larger ones.
/// (Not on Windows, where a file made long takes its room on the disk.)
#[cfg(unix)]
#[test]
fn a_very_large_file_is_sent_in_larger_parts() {
    let xml = "<R><UploadId>u1</UploadId></R>";
    let begun = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{xml}",
        xml.len()
    )
    .into_bytes();
    let refused = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_vec();
    let withdrawn = b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".to_vec();
    let (endpoint, got) = local_server(vec![begun, refused, withdrawn]);
    let c = Client::new(Settings {
        endpoint,
        ..settings()
    })
    .unwrap();
    let tmp = idn_common::testing::TempDir::new("s3-very-large");
    let file = tmp.join("multitrack.wav");
    File::create(&file).unwrap().set_len(100 << 30).unwrap();
    // (Refused at its first part: its size is what is looked at.)
    let e = c.put_file("big", &file, "", &mut |_, _| true).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    let wait = Duration::from_secs(10);
    assert!(got.recv_timeout(wait).unwrap().0.starts_with("POST "));
    let (head, body) = got.recv_timeout(wait).unwrap();
    assert!(head.contains("partNumber=1"), "{head}");
    assert_eq!(body.len(), 11 << 20);
}

/// A store to test in, when `IDN_TEST_S3` names one.
fn live() -> Option<Client> {
    let v = idn_common::testing::need_value("s3", "IDN_TEST_S3")?;
    let p: Vec<&str> = v.split(',').map(str::trim).collect();
    assert_eq!(
        p.len(),
        5,
        "IDN_TEST_S3: endpoint,region,bucket,access key,secret key"
    );
    Some(
        Client::new(Settings {
            endpoint: p[0].into(),
            region: p[1].into(),
            bucket: p[2].into(),
            access_key: p[3].into(),
            secret_key: p[4].into(),
            part_mb: 5,
            ..Default::default()
        })
        .unwrap(),
    )
}

fn unique(part: &str) -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("idn-test/{part}-{n}")
}

#[test]
fn objects_are_put_read_listed_and_deleted_in_a_real_store() {
    let Some(c) = live() else {
        return;
    };
    c.check().unwrap();
    let dir = unique("small");
    let key = format!("{dir}/a b+c~é/clip 1.opus");
    assert_eq!(c.get(&key).unwrap(), None);
    assert_eq!(c.head(&key).unwrap(), None);
    assert_eq!(c.get_range(&key, 0, 4).unwrap(), None);
    c.put(&key, b"0123456789", "audio/ogg").unwrap();
    assert_eq!(c.get(&key).unwrap().as_deref(), Some(&b"0123456789"[..]));
    assert_eq!(c.head(&key).unwrap(), Some(10));
    assert_eq!(
        c.get_range(&key, 2, 3).unwrap(),
        Some((b"234".to_vec(), 10))
    );
    assert_eq!(
        c.get_range(&key, 8, 100).unwrap(),
        Some((b"89".to_vec(), 10))
    );
    assert_eq!(c.get_range(&key, 10, 5).unwrap(), Some((Vec::new(), 10)));
    c.put(&format!("{dir}/z"), b"", "").unwrap();
    let listed = c.list(&format!("{dir}/"), 10).unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|o| (o.key.as_str(), o.size))
            .collect::<Vec<_>>(),
        vec![(key.as_str(), 10), (format!("{dir}/z").as_str(), 0)]
    );
    let now = Client::now();
    for o in &listed {
        assert!(o.modified.is_some_and(|t| t.abs_diff(now) < 3600), "{o:?}");
        assert!(!o.etag.is_empty() && !o.etag.contains('"'), "{o:?}");
    }
    let head = c.head_object(&key).unwrap().unwrap();
    assert_eq!(head.size, 10);
    assert_eq!(head.etag, listed[0].etag);
    assert!(
        head.modified.is_some_and(|t| t.abs_diff(now) < 3600),
        "{head:?}"
    );
    assert_eq!(c.head_object(&format!("{dir}/none")).unwrap(), None);

    // Every object, one at a time; an error from the caller stops the listing.
    let mut all = Vec::new();
    c.list_all(&format!("{dir}/"), &mut |o| {
        all.push(o);
        Ok(())
    })
    .unwrap();
    assert_eq!(all, listed);
    let mut calls = 0;
    let e = c
        .list_all(&format!("{dir}/"), &mut |_| {
            calls += 1;
            Err(io::Error::other("enough"))
        })
        .unwrap_err();
    assert_eq!((calls, e.to_string().as_str()), (1, "enough"));

    // Folders directly under a prefix, with or without its trailing slash.
    c.put(&format!("{dir}/f1/x"), b"x", "").unwrap();
    c.put(&format!("{dir}/f2/y/z"), b"z", "").unwrap();
    let folders = vec!["a b+c~é".to_owned(), "f1".into(), "f2".into()];
    assert_eq!(c.list_folders(&dir).unwrap(), folders);
    assert_eq!(c.list_folders(&format!("{dir}/")).unwrap(), folders);
    assert_eq!(
        c.list_folders(&format!("{dir}/f2")).unwrap(),
        vec!["y".to_owned()]
    );
    assert!(c.list_folders(&format!("{dir}/f1")).unwrap().is_empty());

    // A copy inside the bucket, its key encoded in the copy's source.
    let copied = format!("{dir}/copy 2+é#?");
    c.copy(&key, &copied).unwrap();
    assert_eq!(c.get(&copied).unwrap().as_deref(), Some(&b"0123456789"[..]));
    let e = c.copy(&format!("{dir}/none"), &copied).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");

    // A streamed read; an error from the sink stops it.
    let mut got = Vec::new();
    let n = c
        .get_stream(&copied, &mut |p| {
            got.extend_from_slice(p);
            Ok(())
        })
        .unwrap();
    assert_eq!((n, got.as_slice()), (Some(10), &b"0123456789"[..]));
    assert_eq!(
        c.get_stream(&format!("{dir}/none"), &mut |_| Ok(()))
            .unwrap(),
        None
    );
    let e = c
        .get_stream(&copied, &mut |_| Err(io::Error::other("enough")))
        .unwrap_err();
    assert_eq!(e.to_string(), "enough");
    for k in [copied, format!("{dir}/f1/x"), format!("{dir}/f2/y/z")] {
        c.delete(&k).unwrap();
    }
    let (page, next) = c.list_page(&format!("{dir}/"), None, 1).unwrap();
    assert_eq!(page.len(), 1);
    let (page2, next2) = c.list_page(&format!("{dir}/"), next.as_deref(), 1).unwrap();
    assert_eq!(page2[0].key, format!("{dir}/z"));
    assert!(next.is_some() && next2.is_none());
    c.delete(&key).unwrap();
    c.delete(&key).unwrap();
    c.delete(&format!("{dir}/z")).unwrap();
    assert!(c.list(&format!("{dir}/"), 10).unwrap().is_empty());
}

#[test]
fn a_large_file_goes_in_parts_and_comes_back_in_ranges() {
    let Some(c) = live() else {
        return;
    };
    let tmp = std::env::temp_dir().join(format!("idn-s3-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    // (Two full parts and a short one; bytes that differ along the file.)
    let size = (5usize << 20) * 2 + 12_345;
    let data: Vec<u8> = (0..size)
        .map(|i| (i % 251) as u8 ^ (i >> 16) as u8)
        .collect();
    let from = tmp.join("from.bin");
    std::fs::write(&from, &data).unwrap();
    let key = unique("large");
    let mut seen = vec![(0, size as u64)];
    c.put_file(&key, &from, "application/octet-stream", &mut |done, all| {
        seen.push((done, all));
        true
    })
    .unwrap();
    // (Told often enough that a caller waiting in it sets the pace.)
    assert!(
        seen.windows(2)
            .all(|w| w[1].0 > w[0].0 && w[1].0 - w[0].0 <= 256 << 10)
    );
    assert_eq!(seen.last(), Some(&(size as u64, size as u64)));
    assert_eq!(c.head(&key).unwrap(), Some(size as u64));
    // Its SHA-256, when asked for: kept by the store, and by a copy inside it.
    let summed = unique("summed");
    c.put_file_with_sum(&summed, &from, "", &mut |_, _| true)
        .unwrap();
    let moved = unique("summed-copy");
    c.copy(&summed, &moved).unwrap();
    for k in [summed, moved] {
        let noted = c.head_object(&k).unwrap().unwrap().sha256;
        assert_eq!(noted, Some(sign::sha256_hex(&data)));
        c.delete(&k).unwrap();
    }
    let to = tmp.join("to.bin");
    let mut seen = vec![(0, size as u64)];
    assert!(
        c.get_to_file(&key, &to, &mut |done, all| {
            seen.push((done, all));
            true
        })
        .unwrap()
    );
    assert!(
        seen.windows(2)
            .all(|w| w[1].0 > w[0].0 && w[1].0 - w[0].0 <= 256 << 10)
    );
    assert_eq!(seen.last(), Some(&(size as u64, size as u64)));
    assert!(std::fs::read(&to).unwrap() == data);
    assert!(!tmp.join("to.bin.part").exists());
    // A copy in parts (forced here for an object under the one-request limit).
    let key3 = unique("copied");
    c.copy_with(&key, &key3, 0, 5, &mut || false).unwrap();
    let head = c.head_object(&key3).unwrap().unwrap();
    assert_eq!(head.size, size as u64);
    let mut back = Vec::new();
    c.get_stream(&key3, &mut |p| {
        back.extend_from_slice(p);
        Ok(())
    })
    .unwrap();
    assert!(back == data);
    c.delete(&key3).unwrap();
    // A fetch stopped part way is carried on.
    let again = tmp.join("again.bin");
    let stopped = c.get_to_file(&key, &again, &mut |_, _| false).unwrap_err();
    assert_eq!(stopped.kind(), io::ErrorKind::Interrupted);
    assert!(tmp.join("again.bin.part").exists() && !again.exists());
    assert!(c.get_to_file(&key, &again, &mut |_, _| true).unwrap());
    assert!(std::fs::read(&again).unwrap() == data);
    // A stopped upload leaves no object.
    let key2 = unique("stopped");
    let e = c.put_file(&key2, &from, "", &mut |_, _| false).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert_eq!(c.head(&key2).unwrap(), None);
    assert!(
        !c.get_to_file(&key2, &tmp.join("none.bin"), &mut |_, _| true)
            .unwrap()
    );
    c.delete(&key).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn wrong_keys_and_a_missing_bucket_are_said_plainly() {
    let Some(c) = live() else {
        return;
    };
    let mut wrong = c.settings().clone();
    wrong.secret_key.push('x');
    let e = Client::new(wrong).unwrap().check().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    assert!(!e.to_string().contains(&c.settings().secret_key));
    let mut none = c.settings().clone();
    none.bucket = "idn-no-such-bucket-here".into();
    let e = Client::new(none).unwrap().check().unwrap_err();
    assert!(refusal(&e).is_some(), "{e}");
}
