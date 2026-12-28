//! Files sent, in one request and in parts.

use super::*;
use crate::parts::part_size;
use std::fs::File;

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

/// A file goes with its SHA-256 for the store to check; one that refuses it gets the file
/// without, and isn't asked again.
#[test]
fn a_store_is_given_the_sum_unless_it_refuses_it() {
    let refused = "<Error><Code>InvalidRequest</Code></Error>";
    let (endpoint, got) = local_server(vec![
        answer("200 OK", "", ""),
        answer("400 Bad Request", "", refused),
        answer("200 OK", "", ""),
        answer("200 OK", "", ""),
        answer(
            "400 Bad Request",
            "",
            "<Error><Code>BadDigest</Code></Error>",
        ),
    ]);
    let set = Settings {
        endpoint,
        ..settings()
    };
    let c = Client::new(set.clone()).unwrap();
    let tmp = idn_common::testing::TempDir::new("s3-checked");
    let file = tmp.join("abc");
    std::fs::write(&file, b"abc").unwrap();
    let sum = || {
        let (head, body) = got.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(body, b"abc");
        header_of(&head, CHECKSUM)
    };
    let abc = Some("ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=".to_owned());
    let put = |c: &Client| c.put_file_checked("abc", &file, "", &mut None, &mut |_, _| true);
    put(&c).unwrap();
    assert_eq!(sum(), abc);
    put(&c).unwrap();
    assert_eq!((sum(), sum()), (abc.clone(), None));
    put(&c).unwrap();
    assert_eq!(sum(), None);
    // Other bytes came than were sent: that is no reason to do without.
    let c = Client::new(set).unwrap();
    let e = put(&c).unwrap_err();
    assert_eq!(refusal(&e).unwrap().code.as_deref(), Some("BadDigest"));
    assert_eq!(sum(), abc);
}

/// An upload in parts that is stopped goes on after the parts the store has; one changed
/// since begins anew, and what the store had is withdrawn.
#[test]
fn a_stopped_upload_goes_on_from_its_parts() {
    let begun = |id: &str| answer("200 OK", "", &format!("<R><UploadId>{id}</UploadId></R>"));
    let part = answer("200 OK", "ETag: \"t\"\r\n", "");
    let ended = answer("200 OK", "", "<CompleteMultipartUploadResult/>");
    let (endpoint, got) = local_server(vec![
        begun("u1"),
        part.clone(),
        // (The second part's request is ended by its own side.)
        part.clone(),
        part.clone(),
        ended,
        begun("u2"),
        part.clone(),
        part.clone(),
        answer("204 No Content", "", ""),
        begun("u3"),
        part,
    ]);
    let c = Client::new(Settings {
        endpoint,
        part_mb: 5,
        ..settings()
    })
    .unwrap();
    let tmp = idn_common::testing::TempDir::new("s3-goes-on");
    let file = tmp.join("large");
    let first = 5u64 << 20;
    std::fs::write(&file, vec![1u8; first as usize + 9]).unwrap();
    let mut left = None;
    let stop = |left: &mut Option<Begun>, most: u64| {
        c.put_file_checked("large", &file, "", left, &mut |done, _| done <= most)
            .unwrap_err()
    };
    assert_eq!(stop(&mut left, first).kind(), io::ErrorKind::Interrupted);
    assert_eq!(left.as_ref().unwrap().sent(), first);
    let mut told = Vec::new();
    c.put_file_checked("large", &file, "", &mut left, &mut |done, _| {
        told.push(done);
        true
    })
    .unwrap();
    assert!(left.is_none());
    assert!(told.iter().all(|t| *t > first), "only the rest: {told:?}");
    let mut lines = Vec::new();
    let ended = loop {
        let (head, body) = got.recv_timeout(Duration::from_secs(10)).unwrap();
        lines.push(head.lines().next().unwrap_or_default().to_owned());
        if body.starts_with(b"<CompleteMultipartUpload>") {
            break String::from_utf8(body).unwrap();
        }
    };
    let ones = lines.iter().filter(|l| l.contains("partNumber=1&"));
    assert_eq!(ones.count(), 1, "{lines:?}");
    assert_eq!(ended.matches("<ChecksumSHA256>").count(), 2);
    assert!(lines.iter().all(|l| !l.starts_with("DELETE ")));

    stop(&mut left, first);
    assert!(left.is_some());
    std::fs::write(&file, vec![2u8; first as usize + 10]).unwrap();
    // (Stopped at once: only what is withdrawn and begun is looked at.)
    stop(&mut left, 0);
    let mut lines = Vec::new();
    while let Ok((head, _)) = got.recv_timeout(Duration::from_secs(2)) {
        lines.push(head.lines().next().unwrap_or_default().to_owned());
    }
    let withdrawn = lines.iter().position(|l| l.starts_with("DELETE "));
    assert!(
        lines[withdrawn.unwrap()].contains("uploadId=u2"),
        "{lines:?}"
    );
}

/// An upload gone on with that the store no longer has is begun again; that one, stopped, is
/// left to go on from as the first was.
#[test]
fn an_upload_begun_again_is_gone_on_with_too() {
    let begun = |id: &str| answer("200 OK", "", &format!("<R><UploadId>{id}</UploadId></R>"));
    let part = answer("200 OK", "ETag: \"t\"\r\n", "");
    let gone = "<Error><Code>NoSuchUpload</Code></Error>";
    let (endpoint, got) = local_server(vec![
        begun("u1"),
        part.clone(),
        // (The second part's request is ended by its own side, here and below.)
        part.clone(),
        answer("404 Not Found", "", gone),
        begun("u2"),
        part.clone(),
        part.clone(),
        part,
        answer("200 OK", "", "<CompleteMultipartUploadResult/>"),
    ]);
    let c = Client::new(Settings {
        endpoint,
        part_mb: 5,
        ..settings()
    })
    .unwrap();
    let tmp = idn_common::testing::TempDir::new("s3-begun-again");
    let file = tmp.join("large");
    let first = 5u64 << 20;
    std::fs::write(&file, vec![1u8; first as usize + 9]).unwrap();
    let mut left = None;
    let e = c
        .put_file_checked("large", &file, "", &mut left, &mut |done, _| done <= first)
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    assert_eq!(left.as_ref().unwrap().id, "u1");
    // Gone on with, refused, begun again from the first byte, and stopped in its second part.
    let mut again = false;
    let e = c
        .put_file_checked("large", &file, "", &mut left, &mut |done, _| {
            again |= done < first;
            !again || done <= first
        })
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    assert!(again);
    let b = left.as_ref().expect("the one begun again");
    assert_eq!((b.id.as_str(), b.sent()), ("u2", first));
    let mut told = Vec::new();
    c.put_file_checked("large", &file, "", &mut left, &mut |done, _| {
        told.push(done);
        true
    })
    .unwrap();
    assert!(left.is_none());
    assert!(told.iter().all(|t| *t > first), "only the rest: {told:?}");
    let mut lines = Vec::new();
    loop {
        let (head, body) = got.recv_timeout(Duration::from_secs(10)).unwrap();
        lines.push(head.lines().next().unwrap_or_default().to_owned());
        if body.starts_with(b"<CompleteMultipartUpload>") {
            break;
        }
    }
    assert!(lines.last().unwrap().contains("uploadId=u2"), "{lines:?}");
    assert!(lines.iter().all(|l| !l.starts_with("DELETE ")), "{lines:?}");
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
