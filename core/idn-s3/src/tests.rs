//! The client's tests, and what the files of them share.

use super::*;
use crate::copy::copy_source;
use idn_common::epoch::rfc3339;
use std::io::{BufRead, Read, Write};

mod check;
mod copy;
mod fetch;
mod headers;
mod listing;
mod live;
mod upload;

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

/// A store that takes connections and never answers is given up after the time set.
#[test]
fn a_silent_store_is_waited_for_as_long_as_told() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = Client::new(Settings {
        endpoint: format!("http://{}", l.local_addr().unwrap()),
        ..settings()
    })
    .unwrap();
    c.clone().set_patience(Duration::from_millis(200));
    let began = std::time::Instant::now();
    assert!(c.check().is_err());
    assert!(began.elapsed() < Duration::from_secs(20), "not the minute");
}

/// A client with an end is done by then, whatever the settings let each wait take; the one it
/// was made from has none.
#[test]
fn a_clients_requests_are_over_by_the_end_given() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = Client::new(Settings {
        endpoint: format!("http://{}", l.local_addr().unwrap()),
        ..settings()
    })
    .unwrap();
    let began = std::time::Instant::now();
    let ended = c.until(began + Duration::from_millis(300));
    let e = ended.check().unwrap_err();
    assert!(
        matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        "{e}"
    );
    // (Past it: nothing is asked any more.)
    assert_eq!(ended.check().unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(began.elapsed() < Duration::from_secs(20), "not the minute");
    assert!(c.until.is_none());
}

/// A listing a silent store is asked for ends when it is stopped, and its connection with it.
#[test]
fn a_listing_of_a_silent_store_ends_at_a_stop() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let c = Client::new(Settings {
        endpoint: format!("http://{}", l.local_addr().unwrap()),
        ..settings()
    })
    .unwrap()
    .stopped_by(stop.clone());
    let asked = std::thread::spawn(move || c.list_folders("a"));
    let (mut end, _) = l.accept().unwrap();
    // (Asked: it waits for the answer from here on.)
    assert!(end.read(&mut [0u8; 16]).unwrap() > 0);
    let began = std::time::Instant::now();
    stop.store(true, Ordering::Relaxed);
    let e = asked.join().unwrap().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    assert!(began.elapsed() < Duration::from_secs(5), "not the minute");
    end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut rest = Vec::new();
    end.read_to_end(&mut rest)
        .expect("the connection is closed");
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

/// An answer of [`local_server`] with these headers and this body.
fn answer(status: &str, more: &str, body: &str) -> Vec<u8> {
    let n = body.len();
    format!("HTTP/1.1 {status}\r\n{more}Content-Length: {n}\r\n\r\n{body}").into_bytes()
}

/// The value of header `name` in a request's head.
fn header_of(head: &str, name: &str) -> Option<String> {
    let mut all = head.lines().filter_map(|l| l.split_once(": "));
    all.find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim().to_owned())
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
