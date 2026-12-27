//! Bytes on their way, sent and read as they come.

use super::*;
use idn_web::httpc::STEP;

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
