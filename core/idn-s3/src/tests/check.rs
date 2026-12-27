//! An object checked against its file.

use super::*;
use std::path::Path;

/// An object against its file: by the SHA-256 the store keeps, whole or of its parts, else by
/// a tag that is an MD5; a tag that is none says nothing.
#[test]
fn an_object_is_checked_by_what_the_store_keeps() {
    let tmp = idn_common::testing::TempDir::new("s3-check");
    let file = tmp.join("abc");
    std::fs::write(&file, b"abc").unwrap();
    let hex = sign::sha256_hex(b"abc");
    let check = |file: &Path, size: u64, sha: &str, answers: Vec<Vec<u8>>| {
        let (endpoint, _got) = local_server(answers);
        let c = Client::new(Settings {
            endpoint,
            part_mb: 5,
            ..settings()
        })
        .unwrap();
        c.check_file("k", file, size, sha, &mut || true).unwrap()
    };
    let has = |size: usize, more: &str| {
        format!("HTTP/1.1 200 OK\r\n{more}Content-Length: {size}\r\n\r\n").into_bytes()
    };
    let abc = |answers| check(&file, 3, &hex, answers);
    let sum = |b: &[u8]| format!("{CHECKSUM}: {}\r\n", sign::sha256_base64(b));
    let same = |how| Stored::Same(how);
    assert_eq!(abc(vec![has(3, &sum(b"abc"))]), same("sha256"));
    assert_eq!(abc(vec![has(3, &sum(b"abd"))]), Stored::Other);
    assert_eq!(abc(vec![has(4, &sum(b"abc"))]), Stored::Other);
    let md5 = "ETag: \"900150983cd24fb0d6963f7d28e17f72\"\r\n";
    assert_eq!(abc(vec![has(3, md5)]), same("md5"));
    let other = "ETag: \"900150983cd24fb0d6963f7d28e17f73\"\r\n";
    assert_eq!(abc(vec![has(3, other)]), Stored::SameSize);
    assert_eq!(abc(vec![has(3, "")]), Stored::SameSize);
    let gone = || b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
    assert_eq!(abc(vec![gone()]), Stored::NotThere);
    // A store that refuses to be asked for its hash is asked without.
    let no = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n".to_vec();
    assert_eq!(abc(vec![no, has(3, md5)]), same("md5"));

    let large = tmp.join("large");
    let bytes = vec![7u8; (5 << 20) + 9];
    std::fs::write(&large, &bytes).unwrap();
    let mut hashes = Vec::new();
    for p in bytes.chunks(5 << 20) {
        let h = ring::digest::digest(&ring::digest::SHA256, p);
        hashes.extend_from_slice(h.as_ref());
    }
    let of_parts = sign::sha256_base64(&hashes);
    let whole = sign::sha256_hex(&bytes);
    let large = |more: String| {
        check(
            &large,
            bytes.len() as u64,
            &whole,
            vec![has(bytes.len(), &more)],
        )
    };
    assert_eq!(
        large(format!("{CHECKSUM}: {of_parts}-2\r\n")),
        same("sha256")
    );
    assert_eq!(
        large(format!("{CHECKSUM}: {of_parts}-3\r\n")),
        Stored::SameSize
    );
    let wrong = sign::sha256_base64(b"other");
    assert_eq!(large(format!("{CHECKSUM}: {wrong}-2\r\n")), Stored::Other);
}
