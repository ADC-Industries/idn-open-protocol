//! What an answer's headers say, read.

use super::*;
use crate::headers::{bare_etag, http_date};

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
